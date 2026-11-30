"""Feature F06 (Tier 2): Auth QR login boundary, rate-limit, narrow PTY, and SIGINT safety."""

from __future__ import annotations

import re
import signal
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import FaultRule, MultiDcMockCluster
from harness.pty_driver import PtySession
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

        argv = [str(tdl_bin), "login", "-T", "qr"]
        with PtySession(
            argv,
            env=sandbox.env(cluster.dc_map_env()),
            cwd=sandbox.workdir,
            cols=80,
            rows=40,
        ) as pty_sess:
            rc = pty_sess.wait(timeout=15.0)
            output = pty_sess.raw_output.decode("utf-8", errors="replace")
            assert pty_sess.slave_termios_is_canonical_echo() is True
            assert "panicked at" not in output.lower()
            if rc == 0:
                assert len(cluster.state.authorized_keys) >= 1
                assert any(
                    e.rpc_name == "auth.exportLoginToken" for e in cluster.state.audit_log
                )
                assert any(ch in output for ch in ("▄", "▀", "█"))
            else:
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

        argv = [str(tdl_bin), "login", "-T", "qr"]
        with PtySession(
            argv,
            env=sandbox.env(cluster.dc_map_env()),
            cwd=sandbox.workdir,
            cols=80,
            rows=40,
        ) as pty_sess:
            rc = pty_sess.wait(timeout=15.0)
            output = pty_sess.raw_output.decode("utf-8", errors="replace")
            assert rc != 0
            assert "panicked at" not in output.lower()
            assert pty_sess.slave_termios_is_canonical_echo() is True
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
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="auth.importLoginToken",
                action="rpc_error",
                error_code=401,
                error_message="SESSION_PASSWORD_NEEDED",
                remaining=1,
            )
        )
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="auth.checkPassword",
                action="rpc_error",
                error_code=400,
                error_message="PASSWORD_HASH_INVALID",
                remaining=1,
            )
        )

        argv = [str(tdl_bin), "login", "-T", "qr"]
        with PtySession(
            argv,
            env=sandbox.env(cluster.dc_map_env()),
            cwd=sandbox.workdir,
            cols=80,
            rows=40,
        ) as pty_sess:
            pty_sess.read_until(
                re.compile(r"(password|2fa)", re.IGNORECASE), timeout=15.0
            )
            pty_sess.drain(idle_ms=50.0, max_s=0.3)
            pty_sess.send(f"{bad_pwd}\r")
            rc = pty_sess.wait(timeout=15.0)
            output = pty_sess.raw_output.decode("utf-8", errors="replace")
            assert rc != 0
            assert pty_sess.slave_termios_is_canonical_echo() is True

        assert len(cluster.state.authorized_keys) == 0
        assert bad_pwd not in output
        assert_no_secrets_in_tree(sandbox.root, [bad_pwd])


def test_f06_t2_qr_login_narrow_terminal_no_panic(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        cluster.state.qr_polls_before_success = 1
        argv = [str(tdl_bin), "login", "-T", "qr"]
        with PtySession(
            argv,
            env=sandbox.env(cluster.dc_map_env()),
            cwd=sandbox.workdir,
            cols=30,
            rows=20,
        ) as pty_sess:
            rc = pty_sess.wait(timeout=15.0)
            output = pty_sess.raw_output.decode("utf-8", errors="replace")
            assert "panicked at" not in output.lower()
            assert "stack backtrace" not in output.lower()
            assert rc >= 0  # must not die by SIGABRT/SIGSEGV
            assert pty_sess.slave_termios_is_canonical_echo() is True
            if rc == 0:
                assert len(cluster.state.authorized_keys) >= 1
                assert any(
                    e.rpc_name == "auth.exportLoginToken" for e in cluster.state.audit_log
                )
            else:
                assert output.strip(), "Expected non-empty error output on narrow terminal failure"
                assert any(
                    w in output.lower() for w in ("width", "small", "size", "terminal", "qr")
                ), f"Expected terminal/size/QR error message on narrow PTY, got:\n{output}"


def test_f06_t2_qr_login_sigint_restores_cursor_and_termios(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        cluster.state.qr_polls_before_success = 999
        argv = [str(tdl_bin), "login", "-T", "qr"]
        with PtySession(
            argv,
            env=sandbox.env(cluster.dc_map_env()),
            cwd=sandbox.workdir,
            cols=80,
            rows=40,
        ) as pty_sess:
            pty_sess.read_until(re.compile(r"[▀▄█]"), timeout=10.0)
            pty_sess.signal(signal.SIGINT)
            rc = pty_sess.wait(timeout=5.0)
            assert rc != 0
            assert pty_sess.screen.showed_cursor_cleanly is True
            assert pty_sess.screen.exited_alt_screen_cleanly is True
            assert pty_sess.slave_termios_is_canonical_echo() is True

        assert len(cluster.state.authorized_keys) == 0
