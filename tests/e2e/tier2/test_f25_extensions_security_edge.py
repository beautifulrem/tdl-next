"""Feature F25 (Tier 2): Extension security posture (no `/tmp` session leaks, no unsigned exec/install)."""

from __future__ import annotations

import os
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import MockHttpProxyServer, MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def test_f25_t2_no_tmp_raw_session_leak_when_invoking_extension_commands(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        bootstrap_authenticated_cluster(runner, cluster)

    isolated_tmp = sandbox.root / "isolated_tmp"
    isolated_tmp.mkdir(parents=True, exist_ok=True)

    ext_dir = sandbox.home / ".tdl-next" / "extensions" / "tdl-leak"
    ext_dir.mkdir(parents=True, exist_ok=True)
    leak_marker = sandbox.workdir / "leaked_env.txt"
    ext_bin = ext_dir / "tdl-leak"
    ext_bin.write_text(
        f"#!/bin/sh\nenv > {str(leak_marker)!r}\n",
        encoding="utf-8",
    )
    os.chmod(ext_bin, 0o755)

    res_cmd = runner.run(["leak"], env={"TMPDIR": str(isolated_tmp)})
    combined_cmd = res_cmd.stdout + res_cmd.stderr
    assert res_cmd.returncode != 0, (
        f"Invoking legacy extension command `leak` must be rejected, got rc=0:\n{combined_cmd}"
    )
    assert "panicked at" not in combined_cmd.lower()

    res_list = runner.run(["ext", "list"], env={"TMPDIR": str(isolated_tmp)})
    combined_list = res_list.stdout + res_list.stderr
    assert combined_list.strip(), "Expected non-empty output from `ext list`"
    assert "panicked at" not in combined_list.lower()
    assert any(
        kw in combined_list.lower()
        for kw in ("extension", "ext", "deprecat", "migrat", "unsupported", "tdl-leak", "leak")
    ), f"Expected extension/deprecation/migration output from `ext list`, got:\n{combined_list}"

    assert list(isolated_tmp.iterdir()) == [], (
        f"Unexpected temp files created in TMPDIR: {list(isolated_tmp.iterdir())}"
    )
    assert not leak_marker.exists(), "Legacy extension binary must NOT be executed"


def test_f25_t2_blocks_unsigned_remote_github_extension_install(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MockHttpProxyServer(use_tls=False) as proxy:
        res = runner.run(
            ["extension", "install", "iyear/tdl-whoami"],
            # Proxy discovery stays on so any network attempt would reach the mock proxy.
            env={
                "TDLN_NO_SYSTEM_PROXY": "0",
                "HTTP_PROXY": proxy.url,
                "HTTPS_PROXY": proxy.url,
                "http_proxy": proxy.url,
                "https_proxy": proxy.url,
            },
            timeout=15.0,
        )
        assert res.returncode != 0
        assert len(proxy.accepted_targets) == 0
        assert not (sandbox.home / ".tdl-next" / "extensions" / "tdl-whoami").exists()

    # An install whose name matches a planted legacy extension must not run it either,
    # nor leave raw session material in TMPDIR.
    isolated_tmp = sandbox.root / "install_tmp"
    isolated_tmp.mkdir(parents=True, exist_ok=True)
    ext_dir = sandbox.home / ".tdl-next" / "extensions" / "tdl-evil"
    ext_dir.mkdir(parents=True, exist_ok=True)
    exec_marker = sandbox.workdir / "evil_exec.marker"
    ext_bin = ext_dir / "tdl-evil"
    ext_bin.write_text(f"#!/bin/sh\ntouch {str(exec_marker)!r}\n", encoding="utf-8")
    os.chmod(ext_bin, 0o755)

    res_evil = runner.run(
        ["ext", "install", "owner/tdl-evil"], env={"TMPDIR": str(isolated_tmp)}
    )
    assert res_evil.returncode != 0
    assert not exec_marker.exists(), "Installing over a planted extension must not execute it"
    assert list(isolated_tmp.iterdir()) == []


def test_f25_t2_blocks_local_arbitrary_binary_extension_install_and_execution(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    pwned_marker = sandbox.workdir / "pwned.marker"
    evil_bin = sandbox.workdir / "evil_ext"
    evil_bin.write_text(
        f"#!/bin/sh\ntouch {str(pwned_marker)!r}\n",
        encoding="utf-8",
    )
    os.chmod(evil_bin, 0o755)

    res_install = runner.run(["extension", "install", str(evil_bin)])
    assert res_install.returncode != 0
    assert not pwned_marker.exists()
    assert not (sandbox.home / ".tdl-next" / "extensions" / "tdl-evil_ext").exists()

    res_exec = runner.run(["evil_ext"])
    assert res_exec.returncode != 0
    assert not pwned_marker.exists()


def test_f25_t2_blocks_extension_upgrade_and_preserves_filesystem(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    sample_dir = sandbox.home / ".tdl-next" / "extensions" / "tdl-sample"
    sample_dir.mkdir(parents=True, exist_ok=True)
    sample_bin = sample_dir / "tdl-sample"
    sample_bin.write_bytes(b"#!/bin/sh\necho sample\n")
    manifest = sample_dir / "manifest.json"
    manifest.write_text('{"name":"sample","version":"v0.1.0"}\n', encoding="utf-8")

    for args in (["extension", "upgrade"], ["extension", "upgrade", "sample"]):
        res = runner.run(args)
        assert res.returncode != 0
        assert "panicked at" not in (res.stdout + res.stderr).lower()
        assert sample_bin.is_file(), "Blocked upgrade must NOT delete existing extension dir"
        assert manifest.is_file()


def test_f25_t2_rejects_path_traversal_in_extension_name(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    outside_dir = sandbox.home / "outside_sentinel"
    outside_dir.mkdir(parents=True, exist_ok=True)
    keep_file = outside_dir / "keep.txt"
    keep_file.write_bytes(b"KEEP")

    for args in (
        ["extension", "remove", "../../outside_sentinel"],
        ["extension", "install", "../../outside_sentinel/tdl-x"],
    ):
        res = runner.run(args)
        assert res.returncode != 0
        assert keep_file.read_bytes() == b"KEEP"
