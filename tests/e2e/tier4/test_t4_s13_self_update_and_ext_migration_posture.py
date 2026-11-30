"""Tier 4 Scenario 13: Self-update against mock beautifulrem/tdl-next release and extensions deprecation posture."""

from __future__ import annotations

import os
import shutil
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.cli import TdlRunner
from harness.mock_dc_client import MockUpdateServer
from helpers_cluster import sha256_file

if TYPE_CHECKING:
    from conftest import Sandbox

pytestmark = pytest.mark.tier4


def _copy_tdl_to_sandbox(
    runner: TdlRunner, sandbox: Sandbox, subdir: str
) -> tuple[Path, TdlRunner]:
    bin_dir = sandbox.workdir / subdir
    bin_dir.mkdir(parents=True, exist_ok=True)
    target = bin_dir / runner.bin_path.name
    shutil.copy2(runner.bin_path, target)
    os.chmod(target, 0o755)
    return target, TdlRunner(target, sandbox)


def test_t4_s13_self_update_verified_and_ext_deprecation_posture(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """E2E S13: update --dry-run -> verified update --yes -> tamper checksum rejected -> ext deprecation & zero /tmp leaks."""
    # 1. Self-update dry-run and verified replacement on sandbox binary copy.
    new_payload = b"#!/bin/sh\necho mock-tdl-s13-v9.9.9\n"
    local_bin, local_runner = _copy_tdl_to_sandbox(runner, sandbox, "s13_upd_ok")
    try:
        with MockUpdateServer(tag_name="v9.9.9", payload_bytes=new_payload) as srv:
            dry_res = local_runner.run(
                ["update", "--dry-run"],
                env={"TDLN_UPDATE_BASE_URL": srv.base_url},
                check=True,
            )
            assert "Latest: 9.9.9" in f"{dry_res.stdout}\n{dry_res.stderr}"
            dry_paths = [p for _m, p in srv.requests]
            assert "/repos/beautifulrem/tdl-next/releases/latest" in dry_paths
            assert not any(p.startswith("/downloads/") for p in dry_paths)

            local_runner.run(
                ["update", "--yes"],
                env={"TDLN_UPDATE_BASE_URL": srv.base_url},
                check=True,
            )
            upd_paths = [p for _m, p in srv.requests]
            assert "/downloads/tdln_checksums.txt" in upd_paths
            assert local_bin.read_bytes() == new_payload
    finally:
        local_runner.cleanup()

    # 2. Tampered checksum rejected cleanly preserving original binary.
    tamper_bin, tamper_runner = _copy_tdl_to_sandbox(runner, sandbox, "s13_upd_tamper")
    orig_sha = sha256_file(tamper_bin)
    try:
        with MockUpdateServer(tag_name="v9.9.9", tamper_checksum=True) as bad_srv:
            bad_res = tamper_runner.run(
                ["update", "--yes"],
                env={"TDLN_UPDATE_BASE_URL": bad_srv.base_url},
            )
            assert bad_res.returncode != 0
            assert "panicked at" not in bad_res.stderr
            assert sha256_file(tamper_bin) == orig_sha
    finally:
        tamper_runner.cleanup()

    # 3. Extensions deprecation guidance, unsigned install rejection, and zero /tmp raw session leaks.
    isolated_tmp = sandbox.root / "s13_isolated_tmp"
    isolated_tmp.mkdir(parents=True, exist_ok=True)
    ext_dir = sandbox.home / ".tdl-next" / "extensions" / "tdl-evil"
    ext_dir.mkdir(parents=True, exist_ok=True)
    exec_marker = sandbox.workdir / "evil_exec.marker"
    ext_bin = ext_dir / "tdl-evil"
    ext_bin.write_text(
        f"#!/bin/sh\ntouch {str(exec_marker)!r}\n",
        encoding="utf-8",
    )
    os.chmod(ext_bin, 0o755)

    res_list = runner.run(
        ["ext", "list"],
        env={"TMPDIR": str(isolated_tmp), "NO_COLOR": "1"},
    )
    combined_list = (res_list.stdout + res_list.stderr).lower()
    assert combined_list.strip()
    assert "panicked at" not in combined_list
    assert "\x1b[" not in (res_list.stdout + res_list.stderr)
    assert any(
        kw in combined_list
        for kw in ("deprecat", "migrat", "unsupported", "native", "extension")
    )

    res_install = runner.run(
        ["ext", "install", "owner/tdl-evil"],
        env={"TMPDIR": str(isolated_tmp)},
    )
    assert res_install.returncode != 0
    assert not exec_marker.exists()
    assert list(isolated_tmp.iterdir()) == []
