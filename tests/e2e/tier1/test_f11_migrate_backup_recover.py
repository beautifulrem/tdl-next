"""Feature F11 (Tier 1): Native `tdl backup` and `tdl recover` roundtrip."""

from __future__ import annotations

import json
import re
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
import zstandard as zstd

from conftest import Sandbox
from harness.mock_dc_client import MultiDcMockCluster
from helpers_state import assert_mode_secure, find_sqlite_dbs, headless_env
from helpers_pty import provision_mock_session

if TYPE_CHECKING:
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1


def _decode_backup(path: Path) -> dict[str, object]:
    raw = zstd.ZstdDecompressor().decompress(path.read_bytes())
    parsed = json.loads(raw.decode("utf-8"))
    assert isinstance(parsed, dict)
    return parsed


def test_f11_t1_backup_creates_valid_archive_at_custom_dst(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        provision_mock_session(runner, sandbox, cluster, namespace="default")

        out_path = sandbox.workdir / "exports" / "custom.backup.tdln"
        out_path.parent.mkdir(parents=True, exist_ok=True)
        runner.run(["backup", "-d", str(out_path)], env=headless_env(sandbox)).assert_ok()

    assert out_path.is_file()
    assert_mode_secure(out_path, expected_file_mode=0o600, expected_dir_mode=None)

    decoded = _decode_backup(out_path)
    assert "default" in json.dumps(decoded)


def test_f11_t1_backup_default_filename_in_workdir(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        provision_mock_session(runner, sandbox, cluster, namespace="default")

        runner.run(["backup"], env=headless_env(sandbox)).assert_ok()

    backups = list(sandbox.workdir.glob("*.backup.tdln"))
    assert len(backups) == 1, f"Expected 1 default backup file, found {backups}"
    assert re.match(r"^\d{4}-\d{2}-\d{2}-\d{2}_\d{2}_\d{2}\.backup\.tdln$", backups[0].name)
    decoded = _decode_backup(backups[0])
    assert "default" in json.dumps(decoded)


def test_f11_t1_recover_restores_multiple_namespaces_from_backup(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        provision_mock_session(
            runner, sandbox, cluster, namespaces=("default", "alt")
        )

        in_backup = sandbox.workdir / "multi.backup.tdln"
        runner.run(["backup", "-d", str(in_backup)], env=headless_env(sandbox)).assert_ok()

        clean_sb = Sandbox.create(sandbox.root / "recovered")
        clean_env = headless_env(clean_sb, cluster.dc_map_env())
        runner.run(
            ["recover", "-f", str(in_backup)],
            env=clean_env,
            cwd=clean_sb.workdir,
        ).assert_ok()

        dbs = find_sqlite_dbs(clean_sb)
        assert dbs, "Expected SQLite DB after recovering native backup"
        for db in dbs:
            assert_mode_secure(db, expected_file_mode=0o600, expected_dir_mode=0o700)

        acct = runner.run(
            ["account", "ls", "--json"],
            env=clean_env,
            cwd=clean_sb.workdir,
        ).assert_ok()
        assert "default" in acct.stdout and "alt" in acct.stdout

        # Recovered session can authenticate RPCs cleanly against mock DC.
        runner.run(
            ["chat", "ls", "-o", "json"],
            env=clean_env,
            cwd=clean_sb.workdir,
        ).assert_ok()

        verify_backup = clean_sb.workdir / "roundtrip.backup.tdln"
        runner.run(
            ["backup", "-d", str(verify_backup)],
            env=clean_env,
            cwd=clean_sb.workdir,
        ).assert_ok()
        decoded = _decode_backup(verify_backup)
        serialized = json.dumps(decoded)
        assert "default" in serialized and "alt" in serialized
