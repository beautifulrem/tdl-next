from __future__ import annotations

import os
import shutil
import subprocess
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.cli import TdlRunner
from harness.mock_dc_client import MockUpdateServer

if TYPE_CHECKING:
    from conftest import Sandbox

pytestmark = pytest.mark.tier1

_REPO_ROOT = Path(__file__).resolve().parents[3]


def _copy_tdl_to_sandbox(
    runner: TdlRunner, sandbox: Sandbox, subdir: str = "bin"
) -> tuple[Path, TdlRunner]:
    bin_dir = sandbox.workdir / subdir
    bin_dir.mkdir(parents=True, exist_ok=True)
    target = bin_dir / runner.bin_path.name
    shutil.copy2(runner.bin_path, target)
    os.chmod(target, 0o755)
    return target, TdlRunner(target, sandbox)


def test_f24_t1_update_dry_run_targets_beautifulrem_latest(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`tdl update --dry-run` queries `/repos/beautifulrem/tdl-next/releases/latest` without downloading."""
    with MockUpdateServer(tag_name="v9.9.9") as srv:
        res = runner.run(
            ["update", "--dry-run"],
            env={"TDLN_UPDATE_BASE_URL": srv.base_url},
            check=True,
        )

        combined = f"{res.stdout}\n{res.stderr}"
        assert "Latest: 9.9.9" in combined
        paths = [path for _method, path in srv.requests]
        assert "/repos/beautifulrem/tdl-next/releases/latest" in paths
        assert not any(p.startswith("/downloads/") for p in paths)


def test_f24_t1_upgrade_alias_updates_user_writable_binary_without_root(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`tdl upgrade --yes` updates a user-writable sandbox binary without requiring root."""
    new_payload = b"#!/bin/sh\necho mock-tdl-upgraded-v9.9.9\n"
    local_bin, local_runner = _copy_tdl_to_sandbox(runner, sandbox, "upgrade_bin")
    try:
        with MockUpdateServer(tag_name="v9.9.9", payload_bytes=new_payload) as srv:
            local_runner.run(
                ["upgrade", "--yes"],
                env={"TDLN_UPDATE_BASE_URL": srv.base_url},
                check=True,
            )

            paths = [path for _method, path in srv.requests]
            assert "/repos/beautifulrem/tdl-next/releases/latest" in paths
            assert "/downloads/tdln_checksums.txt" in paths
            assert local_bin.read_bytes() == new_payload
    finally:
        local_runner.cleanup()


def test_f24_t1_version_flag_fetches_specific_tag(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`tdl update --version v1.2.3 --yes` fetches `/releases/tags/v1.2.3` and replaces binary."""
    tagged_payload = b"#!/bin/sh\necho mock-tdl-v1.2.3\n"
    local_bin, local_runner = _copy_tdl_to_sandbox(runner, sandbox, "tag_bin")
    try:
        with MockUpdateServer(tag_name="v1.2.3", payload_bytes=tagged_payload) as srv:
            local_runner.run(
                ["update", "--version", "v1.2.3", "--yes"],
                env={"TDLN_UPDATE_BASE_URL": srv.base_url},
                check=True,
            )

            paths = [path for _method, path in srv.requests]
            assert "/repos/beautifulrem/tdl-next/releases/tags/v1.2.3" in paths
            assert "/downloads/tdln_checksums.txt" in paths
            assert local_bin.read_bytes() == tagged_payload
    finally:
        local_runner.cleanup()


def test_f24_t1_force_flag_reinstalls_verified_release(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`tdl update --force --yes` forces verified download and replacement even if current."""
    forced_payload = b"#!/bin/sh\necho mock-tdl-forced\n"
    local_bin, local_runner = _copy_tdl_to_sandbox(runner, sandbox, "force_bin")
    try:
        with MockUpdateServer(tag_name="v9.9.9", payload_bytes=forced_payload) as srv:
            local_runner.run(
                ["update", "--force", "--yes"],
                env={"TDLN_UPDATE_BASE_URL": srv.base_url},
                check=True,
            )

            paths = [path for _method, path in srv.requests]
            assert "/downloads/tdln_checksums.txt" in paths
            assert any(
                p.startswith("/downloads/tdln_") and p != "/downloads/tdln_checksums.txt"
                for p in paths
            )
            assert local_bin.read_bytes() == forced_payload
    finally:
        local_runner.cleanup()


def test_f24_t1_install_scripts_syntax_and_f24_contract() -> None:
    """`scripts/install.{sh,ps1}` pass syntax checks, target `beautifulrem/tdl-next`, and verify SHA-256.

    Note: `scripts/install.sh` and `scripts/install.ps1` remain on the Go baseline (`iyear/tdl`)
    for F24 (`beautifulrem/tdl-next` + `tdln_checksums.txt` SHA-256).
    """
    install_sh = _REPO_ROOT / "scripts" / "install.sh"
    install_ps1 = _REPO_ROOT / "scripts" / "install.ps1"
    assert install_sh.is_file()
    assert install_ps1.is_file()

    syntax = subprocess.run(
        ["bash", "-n", str(install_sh)],
        capture_output=True,
        text=True,
        check=False,
    )
    assert syntax.returncode == 0, f"bash -n failed: {syntax.stderr}"

    sh_text = install_sh.read_text(encoding="utf-8")
    ps1_text = install_ps1.read_text(encoding="utf-8")

    assert "beautifulrem" in sh_text and "tdln" in sh_text
    assert "tdln_checksums.txt" in sh_text
    assert "sha256" in sh_text.lower() or "shasum" in sh_text.lower()

    assert "beautifulrem" in ps1_text and "tdln" in ps1_text
    assert "tdln_checksums.txt" in ps1_text
    assert "sha256" in ps1_text.lower()
