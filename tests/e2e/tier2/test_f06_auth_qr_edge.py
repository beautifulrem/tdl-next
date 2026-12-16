"""Feature F06 (Tier 2): Auth QR login boundary, rate-limit, narrow PTY, and SIGINT safety."""

from __future__ import annotations

import re
import signal
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import FaultRule, MultiDcMockCluster
from helpers_pty import finish_login, login_terminal
from helpers_state import assert_no_secrets_in_tree

if TYPE_CHECKING:
    from conftest import Sandbox

pytestmark = pytest.mark.tier2


def test_f06_t2_qr_login_flood_wait_handled_or_retried(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        cluster.state.qr_polls_before_success = 1
        cluster.faults.inject_flood_wait("auth.exportLoginToken", seconds=1, times=1)

        with login_terminal(tdl_bin, sandbox, cluster, "qr") as pty_sess:
            output = finish_login(pty_sess, 4)
            assert len(cluster.state.authorized_keys) == 0
            assert any(w in output.lower() for w in ("flood", "wait", "rate"))


def test_f06_t2_qr_login_token_expired_error(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="auth.exportLoginToken",
                action="rpc_error",
                error_code=400,
                error_message="AUTH_TOKEN_EXPIRED",
                remaining=None,
            )
        )

        with login_terminal(tdl_bin, sandbox, cluster, "qr") as pty_sess:
            assert "AUTH_TOKEN_EXPIRED" in finish_login(pty_sess, 2)
            assert pty_sess.screen.showed_cursor_cleanly is True

        assert len(cluster.state.authorized_keys) == 0


def test_f06_t2_qr_login_wrong_2fa_password_rejected(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    bad_pwd = "bad-pwd"
    with MultiDcMockCluster() as cluster:
        cluster.state.qr_migrate_dc = 2
        cluster.state.qr_polls_before_success = 1
        cluster.state.expected_password = "correct-qr-2fa-pass"
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="auth.importLoginToken",
                action="rpc_error",
                error_code=401,
                error_message="SESSION_PASSWORD_NEEDED",
                remaining=1,
            )
        )

        with login_terminal(tdl_bin, sandbox, cluster, "qr") as pty_sess:
            pty_sess.read_until(
                re.compile(r"(password|2fa)", re.IGNORECASE), timeout=15.0
            )
            pty_sess.drain(idle_ms=50.0, max_s=0.3)
            pty_sess.send(f"{bad_pwd}\r")
            output = finish_login(pty_sess, 3)
            assert "invalid 2fa password" in output.lower(), (
                f"Expected invalid 2FA password diagnostic, got:\n{output}"
            )

        assert len(cluster.state.authorized_keys) == 0
        assert bad_pwd not in output
        assert_no_secrets_in_tree(sandbox.root, [bad_pwd])


def test_f06_t2_qr_login_narrow_terminal_no_panic(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        cluster.state.qr_polls_before_success = 1
        with login_terminal(tdl_bin, sandbox, cluster, "qr", size=(30, 20)) as pty_sess:
            output = finish_login(pty_sess, 0)
            assert "stack backtrace" not in output.lower()
            assert len(cluster.state.authorized_keys) >= 1
            assert "auth.exportLoginToken" in cluster.state.rpc_names


def test_f06_t2_qr_login_sigint_restores_cursor_and_termios(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        cluster.state.qr_polls_before_success = 999
        with login_terminal(tdl_bin, sandbox, cluster, "qr") as pty_sess:
            pty_sess.read_until(re.compile(r"[▀▄█]"), timeout=10.0)
            pty_sess.signal(signal.SIGINT)
            rc = pty_sess.wait(timeout=5.0)
            assert rc == 130
            assert pty_sess.screen.showed_cursor_cleanly is True
            assert pty_sess.screen.exited_alt_screen_cleanly is True
            assert pty_sess.slave_termios_is_canonical_echo() is True

        assert len(cluster.state.authorized_keys) == 0
