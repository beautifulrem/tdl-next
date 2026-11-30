"""Tier 3 Pair 13: Self-Update (`beautifulrem/tdl-next` mock release + SHA-256) + Extensions Deprecation Posture."""

from __future__ import annotations

import os
import shutil
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.cli import TdlRunner
from harness.mock_dc_client import MockSocks5Server, MockUpdateServer
from helpers_cluster import sha256_file
from helpers_pty import has_ansi_csi

if TYPE_CHECKING:
    from conftest import Sandbox

pytestmark = pytest.mark.tier3


def _copy_tdl_to_sandbox(
    runner: TdlRunner,
    sandbox: Sandbox,
    subdir: str,
) -> tuple[Path, TdlRunner]:
    bin_dir = sandbox.workdir / subdir
    bin_dir.mkdir(parents=True, exist_ok=True)
    target = bin_dir / runner.bin_path.name
    shutil.copy2(runner.bin_path, target)
    os.chmod(target, 0o755)
    return target, TdlRunner(target, sandbox)


@pytest.mark.feature("F15", "F24")
def test_t3_self_update_verified_via_socks5_proxy_and_tamper_rejected(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """`update --yes --proxy` fetches `beautifulrem/tdl-next` via SOCKS5, verifies SHA-256, and rejects tampered archive."""
    new_payload = b"#!/bin/sh\necho mock-tdl-proxy-updated-v9.9.9\n"
    local_bin, local_runner = _copy_tdl_to_sandbox(runner, sandbox, "proxy_upd_bin")
    try:
        orig_sha = sha256_file(local_bin)
        with (
            MockUpdateServer(tag_name="v9.9.10", tamper_archive=True) as bad_srv,
            MockSocks5Server() as socks2,
        ):
            bad_res = local_runner.run(
                ["update", "--yes", "--proxy", socks2.url],
                env={"TDLN_UPDATE_BASE_URL": bad_srv.base_url},
                timeout=20.0,
            )
            assert bad_res.returncode != 0
            assert "panicked at" not in bad_res.stderr
            assert len(socks2.accepted_targets) >= 1
            assert sha256_file(local_bin) == orig_sha

        with (
            MockUpdateServer(tag_name="v9.9.9", payload_bytes=new_payload) as srv,
            MockSocks5Server() as socks,
        ):
            local_runner.run(
                ["update", "--yes", "--proxy", socks.url],
                env={"TDLN_UPDATE_BASE_URL": srv.base_url},
                timeout=20.0,
                check=True,
            )
            paths = [path for _method, path in srv.requests]
            assert "/repos/beautifulrem/tdl-next/releases/latest" in paths
            assert "/downloads/tdln_checksums.txt" in paths
            assert len(socks.accepted_targets) >= 1
            assert local_bin.read_bytes() == new_payload
    finally:
        local_runner.cleanup()


@pytest.mark.feature("F24", "F25", "F26")
def test_t3_update_dry_run_and_ext_deprecation_posture_under_no_color_pipe(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """Under `NO_COLOR=1` non-TTY pipe, `update --dry-run` and `ext` stay ANSI-free and block unsigned install."""
    isolated_tmp = sandbox.root / "isolated_tmp"
    isolated_tmp.mkdir(parents=True, exist_ok=True)
    pipe_env = {"NO_COLOR": "1", "TERM": "dumb", "TMPDIR": str(isolated_tmp)}

    with MockUpdateServer(tag_name="v9.9.9") as srv:
        upd_res = runner.run(
            ["update", "--dry-run"],
            input_text="",
            env={**pipe_env, "TDLN_UPDATE_BASE_URL": srv.base_url},
            check=True,
        )
        assert not has_ansi_csi(upd_res.stdout)
        assert not has_ansi_csi(upd_res.stderr)
        paths = [path for _method, path in srv.requests]
        assert "/repos/beautifulrem/tdl-next/releases/latest" in paths
        assert not any(p.startswith("/downloads/") for p in paths)

    list_res = runner.run(["ext", "list"], input_text="", env=pipe_env)
    list_combined = list_res.stdout + list_res.stderr
    assert not has_ansi_csi(list_res.stdout)
    assert not has_ansi_csi(list_res.stderr)
    assert "panicked at" not in list_combined.lower()
    assert any(
        kw in list_combined.lower()
        for kw in ("deprecat", "migrat", "unsupported", "native", "extension")
    ), f"Expected deprecation/migration guidance from `ext list`, got:\n{list_combined}"

    inst_res = runner.run(
        ["ext", "install", "owner/tdl-evil"], input_text="", env=pipe_env
    )
    inst_combined = inst_res.stdout + inst_res.stderr
    assert inst_res.returncode != 0
    assert not has_ansi_csi(inst_res.stdout)
    assert not has_ansi_csi(inst_res.stderr)
    assert "panicked at" not in inst_combined.lower()
    assert any(
        kw in inst_combined.lower()
        for kw in ("deprecat", "migrat", "unsupported", "blocked", "security", "extension")
    ), f"Expected security/deprecation guidance from `ext install`, got:\n{inst_combined}"
    assert not (sandbox.home / ".tdl-next" / "extensions" / "tdl-evil").exists()
    assert list(isolated_tmp.iterdir()) == []
