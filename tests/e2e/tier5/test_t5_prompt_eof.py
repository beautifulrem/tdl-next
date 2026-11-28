"""Tier 5: Closed-pipe / truncated stdin EOF during password prompts exits 2 (Usage)."""

from __future__ import annotations

import subprocess
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from harness.mock_mtproto import MultiDcMockCluster

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier5


def test_t5_backup_encrypt_closed_stdin_exits_usage_2(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    out_file = sandbox.workdir / "eof_backup.tdl.enc"
    proc = subprocess.run(
        [str(tdl_bin), "backup", "--encrypt", "-d", str(out_file)],
        stdin=subprocess.DEVNULL,
        capture_output=True,
        env=sandbox.env(),
        cwd=str(sandbox.workdir),
        timeout=15.0,
        check=False,
    )
    stderr = proc.stderr.decode("utf-8", errors="replace").lower()
    assert proc.returncode == 2, f"Expected rc=2 on password EOF, got {proc.returncode}: {stderr}"
    assert "eof" in stderr
    assert not out_file.exists()


def test_t5_login_code_2fa_truncated_stdin_exits_usage_2_without_check_password(
    runner: TdlRunner,
) -> None:
    with MultiDcMockCluster() as cluster:
        cluster.state.require_2fa = True
        cluster.state.expected_phone_code = "12345"

        res = runner.run(
            ["login", "-T", "code"],
            input_text="+8613858528382\n12345\n",
            env=cluster.dc_map_env(),
            timeout=15.0,
        )
        res.assert_exit(2)
        assert "eof" in res.stderr.lower()
        rpcs = [e.rpc_name for e in cluster.state.audit_log]
        assert "auth.checkPassword" not in rpcs
        assert len(cluster.state.authorized_keys) == 0
