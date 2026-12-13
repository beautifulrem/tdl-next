"""Feature F11 (Tier 2): Zstd bomb protection, corrupt archives, strict 0600 perms."""

from __future__ import annotations

import base64
import json
import subprocess
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
import zstandard as zstd

from harness.fixtures import (
    TdataAccount,
    write_backup_tdl,
    write_corrupted_file,
    write_tdata,
)
from harness.mock_dc_client import MultiDcMockCluster
from harness.pty_driver import PtySession
from helpers_cluster import bootstrap_authenticated_cluster
from helpers_state import (
    assert_mode_secure,
    write_custom_zstd_backup,
    write_zstd_bomb_backup_tdl,
)

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def test_recovered_session_without_user_id_blocks_relogin(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    profile = {
        "home_dc": 1,
        "app_kind": "builtin",
        "dc_auth_keys_b64": {"1": base64.b64encode(bytes([42]) * 256).decode()},
    }
    source = write_custom_zstd_backup(
        sandbox.workdir / "session.backup.tdln",
        json.dumps({"version": 1, "namespaces": {"default": profile}}).encode(),
    )
    desktop = sandbox.workdir / "tg"
    write_tdata(
        desktop / "tdata",
        accounts=[TdataAccount(user_id=112233, main_dc=2)],
        passcode=b"",
        suffix="s",
    )
    with MultiDcMockCluster() as cluster:
        env = cluster.dc_map_env()
        report = runner.run(
            ["recover", "-f", str(source), "--json"], env=env, check=True
        ).json()
        assert report["sessions_imported"] == 1
        accounts = runner.run(["account", "ls", "--json"], env=env, check=True).json()
        assert len(accounts) == 1 and accounts[0].get("user_id") is None
        for args in [
            ["desktop", "-d", str(desktop), "--account-index", "0"],
            ["code"],
            ["qr"],
        ]:
            denied = runner.run(
                ["login", "-T", *args], env=env, input_text="", timeout=8
            )
            denied.assert_exit(2)
            assert "already signed in" in denied.stderr
        copy = sandbox.workdir / "copy.backup.tdln"
        runner.run(["backup", "-d", str(copy)], env=env, check=True)
        data = json.loads(zstd.ZstdDecompressor().decompress(copy.read_bytes()))
        saved = data["namespaces"]["default"]
        assert saved.get("user_id") is None
        assert saved["dc_auth_keys_b64"] == profile["dc_auth_keys_b64"]


def test_recovered_session_without_home_dc_address_fails_strict_diagnostics(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    # DC 99 has no built-in address, so the direct check must stay offline.
    profile = {
        "home_dc": 99,
        "app_kind": "builtin",
        "dc_auth_keys_b64": {"99": base64.b64encode(bytes([42]) * 256).decode()},
    }
    source = write_custom_zstd_backup(
        sandbox.workdir / "no-endpoint.backup.tdln",
        json.dumps({"version": 1, "namespaces": {"default": profile}}).encode(),
    )
    restored = runner.run(["recover", "-f", str(source), "--json"], check=True).json()
    assert restored["sessions_imported"] == 1
    for args, code in [(["--strict"], 1), ([], 0)]:
        result = runner.run(["--proxy", "direct", "doctor", "--json", *args])
        doc = result.json()
        assert doc["connectivity"]["home_dc"] == 99
        assert doc["network_probe"]["mtproto_endpoint"] is None
        assert not doc["healthy"]
        assert not doc["connectivity"]["dc_options_ok"]
        assert "99" in doc["connectivity"]["dc_options_error"]
        result.assert_exit(code)


@pytest.mark.parametrize("foreign_key", [False, True])
def test_configuration_without_home_dc_key_stays_signed_out(
    runner: TdlRunner, sandbox: Sandbox, tdl_bin: Path, foreign_key: bool
) -> None:
    keys = {"2": base64.b64encode(bytes([42]) * 256).decode()} if foreign_key else {}
    profile = {
        "app_kind": "custom",
        "api_id": 123456,
        "app_hash": "fixture-hash",
        "home_dc": 1,
        "dc_auth_keys_b64": keys,
    }
    source = write_custom_zstd_backup(
        sandbox.workdir / "config.backup.tdln",
        json.dumps({"version": 1, "namespaces": {"default": profile}}).encode(),
    )
    with MultiDcMockCluster() as cluster:
        env = cluster.dc_map_env()
        report = runner.run(
            ["recover", "-f", str(source), "--json"], env=env, check=True
        ).json()
        assert runner.run(["account", "ls", "--json"], env=env, check=True).json() == []
        assert report["sessions_imported"] == 0
        assert report["namespaces_imported"] == ["default"]
        runner.run(["chat", "ls", "--json"], env=env).assert_exit(3)
        assert not cluster.state.audit_log
        copy = sandbox.workdir / "copy.backup.tdln"
        runner.run(["backup", "-d", str(copy)], env=env, check=True)
        data = json.loads(zstd.ZstdDecompressor().decompress(copy.read_bytes()))
        saved = data["namespaces"]["default"]
        assert saved["app_hash"] == profile["app_hash"]
        assert saved.get("dc_auth_keys_b64", {}) == keys

        with PtySession(
            [str(tdl_bin), "tui", "--no-animation"],
            env=sandbox.env(env),
            cwd=sandbox.workdir,
            cols=100,
            rows=30,
        ) as tui:
            tui.read_until("Transfers", timeout=10, on_screen=True)
            tui.send_key("6")
            tui.read_until("signed out", timeout=5, on_screen=True)
            tui.send_key("i")
            tui.read_until("Import Telegram Desktop", timeout=5, on_screen=True)
            tui.send_key("Esc")
            tui.drain(idle_ms=100, max_s=0.4)
            tui.send_key("q")
            assert tui.wait(timeout=5) == 0

        bootstrap_authenticated_cluster(runner, cluster)
        accounts = runner.run(["account", "ls", "--json"], env=env, check=True).json()
        assert accounts[0]["user_id"] == cluster.state.self_user.id


def _seed_good_namespace(runner: TdlRunner, sandbox: Sandbox) -> None:
    with MultiDcMockCluster() as cluster:
        bootstrap_authenticated_cluster(runner, cluster, ns="good")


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

    res = runner.run(["recover", "-f", str(bomb_path)], env=sandbox.env(), timeout=15.0)
    res.assert_exit(5)
    combined = (res.stdout + res.stderr).lower()
    assert "panicked at" not in combined
    assert "maximum uncompressed limit" in combined, (
        f"Expected bounded zstd decompression rejection, got:\n{combined}"
    )

    # Existing state must remain uncorrupted
    verify_path = sandbox.workdir / "after_bomb.backup.tdln"
    runner.run(["backup", "-d", str(verify_path)], env=sandbox.env()).assert_ok()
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
        res = runner.run(["recover", "-f", str(bad)], env=sandbox.env())
        assert res.returncode != 0, f"Expected failure recovering {bad}"
        assert "panicked at" not in (res.stdout + res.stderr).lower()

    verify_path = sandbox.workdir / "after_corrupt.backup.tdln"
    runner.run(["backup", "-d", str(verify_path)], env=sandbox.env()).assert_ok()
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
        res = runner.run(["recover", "-f", str(bad)], env=sandbox.env())
        assert res.returncode != 0, f"Expected schema/JSON error on {bad}"
        assert "panicked at" not in (res.stdout + res.stderr).lower()


def test_f11_t2_recover_requires_file_flag_and_rejects_missing_file(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    res_no_flag = runner.run(["recover"], env=sandbox.env())
    assert res_no_flag.returncode != 0
    assert (res_no_flag.stdout + res_no_flag.stderr).strip()

    missing = sandbox.workdir / "does_not_exist.backup.tdln"
    res_missing = runner.run(["recover", "-f", str(missing)], env=sandbox.env())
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
