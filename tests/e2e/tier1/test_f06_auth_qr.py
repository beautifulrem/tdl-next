"""Feature F06 (Tier 1): Auth via QR login (`-T qr`) + 2FA."""

from __future__ import annotations

import re
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import FaultRule, MultiDcMockCluster
from helpers_pty import finish_login, login_terminal
from helpers_state import assert_no_secrets_in_tree

if TYPE_CHECKING:
    from conftest import Sandbox

pytestmark = pytest.mark.tier1


def test_f06_t1_qr_login_renders_code_and_succeeds(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        cluster.state.qr_polls_before_success = 1
        with login_terminal(tdl_bin, sandbox, cluster, "qr") as pty_sess:
            output = finish_login(pty_sess, 0)

        assert any(ch in output for ch in ("▀", "▄", "█"))
        assert "mockuser" in output or "1001" in output
        assert len(cluster.state.authorized_keys) >= 1
        export_calls = cluster.state.rpc_calls("auth.exportLoginToken")
        assert len(export_calls) >= 2


def test_f06_t1_qr_login_case_insensitive_type_flag(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        cluster.state.qr_polls_before_success = 1
        with login_terminal(tdl_bin, sandbox, cluster, "QR") as pty_sess:
            finish_login(pty_sess, 0)

        assert len(cluster.state.authorized_keys) >= 1


def test_f06_t1_qr_login_dc_migration_import_token(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        cluster.state.qr_migrate_dc = 2
        cluster.state.qr_polls_before_success = 1
        with login_terminal(tdl_bin, sandbox, cluster, "qr") as pty_sess:
            finish_login(pty_sess, 0)

        export_dcs = [e.dc_id for e in cluster.state.rpc_calls("auth.exportLoginToken")]
        import_dcs = [e.dc_id for e in cluster.state.rpc_calls("auth.importLoginToken")]
        assert 1 in export_dcs
        assert 2 in import_dcs
        assert len(cluster.state.authorized_keys) >= 1


def test_f06_t1_qr_login_with_2fa_password_prompt(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    qr_secret = "qr-2fa-secret"
    with MultiDcMockCluster() as cluster:
        cluster.state.qr_migrate_dc = 2
        cluster.state.qr_polls_before_success = 1
        cluster.state.expected_password = qr_secret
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
            pty_sess.send(f"{qr_secret}\r")

            output = finish_login(pty_sess, 0)

        rpcs = cluster.state.rpc_names
        assert "account.getPassword" in rpcs
        assert "auth.checkPassword" in rpcs
        assert len(cluster.state.authorized_keys) >= 1
        assert qr_secret not in output
        assert_no_secrets_in_tree(sandbox.root, [qr_secret])


def test_f06_t1_qr_login_clears_qr_area_without_terminal_corruption(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        cluster.state.qr_polls_before_success = 2
        with login_terminal(tdl_bin, sandbox, cluster, "qr") as pty_sess:
            output = finish_login(pty_sess, 0)
            assert pty_sess.screen.exited_alt_screen_cleanly is True
            assert pty_sess.screen.showed_cursor_cleanly is True
            assert "Scan this QR code" not in pty_sess.screen.text()

        assert any(ch in output for ch in ("▄", "▀", "█"))
        assert len(cluster.state.authorized_keys) >= 1
        assert "auth.exportLoginToken" in cluster.state.rpc_names
