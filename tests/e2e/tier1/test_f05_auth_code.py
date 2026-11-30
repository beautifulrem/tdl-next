"""Feature F05 (Tier 1): Auth via phone/SMS code (`-T code`, `--code` alias) + 2FA."""

from __future__ import annotations

import re
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import FaultRule, MultiDcMockCluster
from harness.pty_driver import PtySession
from helpers_state import (
    assert_no_secrets_in_tree,
    login_via_code_pty,
    seed_authenticated_env,
)

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1


def test_f05_t1_login_type_code_happy_path(tdl_bin: Path, sandbox: Sandbox) -> None:
    with MultiDcMockCluster() as cluster:
        cluster.state.require_2fa = False
        cluster.state.expected_phone_code = "12345"

        argv = [str(tdl_bin), "login", "-T", "code"]
        with PtySession(
            argv,
            env=sandbox.env(cluster.dc_map_env()),
            cwd=sandbox.workdir,
            cols=100,
            rows=30,
        ) as pty_sess:
            pty_sess.read_until(re.compile(r"phone", re.IGNORECASE), timeout=15.0)
            pty_sess.drain(idle_ms=50.0, max_s=0.3)
            pty_sess.send("+8613858528382\r")

            pty_sess.read_until(re.compile(r"code", re.IGNORECASE), timeout=15.0)
            pty_sess.drain(idle_ms=50.0, max_s=0.3)
            pty_sess.send("12345\r")

            rc = pty_sess.wait(timeout=15.0)
            output = pty_sess.raw_output.decode("utf-8", errors="replace")
            assert rc == 0, f"login -T code failed ({rc}):\n{output}"
            assert pty_sess.slave_termios_is_canonical_echo() is True

        assert "mockuser" in output or "1001" in output
        assert len(cluster.state.authorized_keys) >= 1
        assert any(e.rpc_name == "auth.signIn" for e in cluster.state.audit_log)


def test_f05_t1_login_deprecated_code_flag_alias(tdl_bin: Path, sandbox: Sandbox) -> None:
    with MultiDcMockCluster() as cluster:
        cluster.state.require_2fa = False
        rc, output = login_via_code_pty(
            tdl_bin,
            sandbox,
            cluster,
            phone="+8613858528382",
            code="12345",
            extra_args=["--code"],
        )
        assert rc == 0, f"login --code alias failed ({rc}):\n{output}"
        assert len(cluster.state.authorized_keys) >= 1
        assert any(e.rpc_name == "auth.signIn" for e in cluster.state.audit_log)


def test_f05_t1_login_code_with_2fa_srp_password(tdl_bin: Path, sandbox: Sandbox) -> None:
    secret_2fa = "super-secret-2fa"
    with MultiDcMockCluster() as cluster:
        cluster.state.require_2fa = True
        rc, output = login_via_code_pty(
            tdl_bin,
            sandbox,
            cluster,
            phone="+8613858528382",
            code="12345",
            password=secret_2fa,
        )
        assert rc == 0, f"login -T code + 2FA failed ({rc}):\n{output}"
        rpcs = [e.rpc_name for e in cluster.state.audit_log]
        assert "auth.signIn" in rpcs
        assert "account.getPassword" in rpcs
        assert "auth.checkPassword" in rpcs
        assert len(cluster.state.authorized_keys) >= 1
        assert secret_2fa not in output
        assert_no_secrets_in_tree(sandbox.root, [secret_2fa])


def test_f05_t1_login_code_persists_session_across_commands(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        send_code_before = sum(
            1 for e in cluster.state.audit_log if e.rpc_name == "auth.sendCode"
        )
        assert send_code_before >= 1

        acct_res = runner.run(["account", "ls", "--json"], env=env).assert_ok()
        parsed_acct = acct_res.json()
        assert parsed_acct is not None

        chat_res = runner.run(["chat", "ls", "-o", "json"], env=env).assert_ok()
        assert chat_res.json() is not None

        send_code_after = sum(
            1 for e in cluster.state.audit_log if e.rpc_name == "auth.sendCode"
        )
        assert send_code_after == send_code_before


def test_f05_t1_login_code_handles_phone_migrate_redirect(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="auth.sendCode",
                action="rpc_error",
                error_code=303,
                error_message="PHONE_MIGRATE_2",
                dc_id=1,
                remaining=1,
            )
        )

        rc, output = login_via_code_pty(
            tdl_bin,
            sandbox,
            cluster,
            phone="+8613858528382",
            code="12345",
        )
        assert rc == 0, f"login -T code PHONE_MIGRATE_2 failed ({rc}):\n{output}"
        send_dcs = [
            e.dc_id for e in cluster.state.audit_log if e.rpc_name == "auth.sendCode"
        ]
        sign_dcs = [
            e.dc_id for e in cluster.state.audit_log if e.rpc_name == "auth.signIn"
        ]
        assert 1 in send_dcs
        assert 2 in send_dcs
        assert 2 in sign_dcs
