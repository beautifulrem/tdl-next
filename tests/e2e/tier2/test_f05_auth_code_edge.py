"""Feature F05 (Tier 2): Auth phone/code boundary, error handling, non-TTY, and SIGINT safety."""

from __future__ import annotations

import re
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import FaultRule, MultiDcMockCluster
from harness.pty_driver import PtySession
from helpers_state import assert_no_secrets_in_tree

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def test_f05_t2_invalid_phone_code_rejected_non_zero(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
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
            pty_sess.send("99999\r")

            rc = pty_sess.wait(timeout=15.0)
            output = pty_sess.raw_output.decode("utf-8", errors="replace")
            assert rc != 0, f"Expected non-zero exit for invalid phone code:\n{output}"
            assert pty_sess.slave_termios_is_canonical_echo() is True

        assert len(cluster.state.authorized_keys) == 0
        assert_no_secrets_in_tree(sandbox.root, ["99999"])


def test_f05_t2_wrong_2fa_password_rejected_no_secret_leak(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    wrong_pwd = "wrong-2fa-pass"
    with MultiDcMockCluster() as cluster:
        cluster.state.require_2fa = True
        cluster.state.expected_password = "correct-2fa-pass"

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

            pty_sess.read_until(
                re.compile(r"(password|2fa)", re.IGNORECASE), timeout=15.0
            )
            pty_sess.drain(idle_ms=50.0, max_s=0.3)
            pty_sess.send(f"{wrong_pwd}\r")

            rc = pty_sess.wait(timeout=15.0)
            output = pty_sess.raw_output.decode("utf-8", errors="replace")
            assert rc == 3, (
                f"Expected Auth exit code 3 for wrong 2FA password, got {rc}:\n{output}"
            )
            assert "invalid 2fa password" in output.lower(), (
                f"Expected invalid 2FA password diagnostic, got:\n{output}"
            )
            assert pty_sess.slave_termios_is_canonical_echo() is True

        assert len(cluster.state.authorized_keys) == 0
        assert wrong_pwd not in output
        assert_no_secrets_in_tree(sandbox.root, [wrong_pwd])


def test_f05_t2_expired_phone_code_error_surfaced(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="auth.signIn",
                action="rpc_error",
                error_code=400,
                error_message="PHONE_CODE_EXPIRED",
                remaining=1,
            )
        )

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
            prompt_end = len(pty_sess.raw_output)
            pty_sess.send("12345\r")

            rc = pty_sess.wait(timeout=15.0)
            post_submit = pty_sess.raw_output[prompt_end:].decode(
                "utf-8", errors="replace"
            )
            assert rc == 3, (
                f"Expected Auth exit 3 on PHONE_CODE_EXPIRED, got {rc}:\n{post_submit}"
            )
            assert "invalid verification code" in post_submit.lower(), (
                f"Expected verification code error after submit, got:\n{post_submit}"
            )

        assert any("PHONE_CODE_EXPIRED" in h for h in cluster.faults.triggered_history)
        assert len(cluster.state.authorized_keys) == 0


def test_f05_t2_non_tty_without_creds_fails_cleanly_no_hang(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        res = runner.run(
            ["login", "-T", "code"],
            input_text="",
            env=cluster.dc_map_env(),
            timeout=10.0,
        )
        assert res.returncode != 0
        assert res.duration_s < 5.0
        assert len(cluster.state.authorized_keys) == 0


def test_f05_t2_ctrl_c_interrupt_restores_termios_and_no_partial_session(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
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
            pty_sess.send_key("Ctrl-C")

            rc = pty_sess.wait(timeout=10.0)
            assert rc == 130
            assert pty_sess.slave_termios_is_canonical_echo() is True

        assert len(cluster.state.authorized_keys) == 0
