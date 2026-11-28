"""Tier 4 Scenario 11: QR login (-T qr + 2FA) + tdata import (passcode & snap path) + account ls + logout."""

from __future__ import annotations

import hashlib
import re
import struct
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from harness.fixtures import TdataAccount, make_deterministic_bytes, write_tdata
from harness.mock_mtproto import MockUser, MultiDcMockCluster
from harness.pty_driver import PtySession
from helpers_m2 import (
    assert_mode_secure,
    assert_no_secrets_in_tree,
    find_sqlite_dbs,
    headless_env,
)

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier4


def test_t4_s11_qr_2fa_and_tdata_passcode_account_lifecycle(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """E2E S11: -n qr_acc login -T qr (DC migrate + 2FA) + -n desk_acc tdata (passcode + snap path) -> account ls -> logout."""
    qr_2fa_secret = "qr-life-2fa-99"
    tdata_passcode = "tdata-pass-88"

    with MultiDcMockCluster() as cluster:
        # 1. QR login with DC migration and 2FA under headless env.
        cluster.state.qr_migrate_dc = 2
        cluster.state.qr_polls_before_success = 1
        cluster.state.require_2fa = True
        cluster.state.self_user = MockUser(
            id=1001, username="qr_user", phone="8613800001101"
        )

        qr_env = headless_env(sandbox, cluster.dc_map_env())
        with PtySession(
            [str(tdl_bin), "-n", "qr_acc", "login", "-T", "qr"],
            env=qr_env,
            cwd=sandbox.workdir,
            cols=80,
            rows=40,
        ) as pty_qr:
            pty_qr.read_until(
                re.compile(r"(password|2fa)", re.IGNORECASE), timeout=15.0
            )
            pty_qr.drain(idle_ms=50.0, max_s=0.3)
            pty_qr.send(f"{qr_2fa_secret}\r")
            rc_qr = pty_qr.wait(timeout=15.0)
            out_qr = pty_qr.raw_output.decode("utf-8", errors="replace")
            assert rc_qr == 0, f"QR + 2FA login failed ({rc_qr}):\n{out_qr}"

        assert any(ch in out_qr for ch in ("▀", "▄", "█"))
        assert qr_2fa_secret not in out_qr
        qr_rpcs = [e.rpc_name for e in cluster.state.audit_log]
        assert "auth.exportLoginToken" in qr_rpcs
        assert "auth.importLoginToken" in qr_rpcs
        assert "account.getPassword" in qr_rpcs
        assert "auth.checkPassword" in qr_rpcs

        # 2. Desktop tdata import with passcode from Linux snap-style directory layout.
        desk_auth_key = make_deterministic_bytes(256, seed=1102)
        desk_key_id = struct.unpack("<q", hashlib.sha1(desk_auth_key).digest()[12:20])[0]
        cluster.state.auth_keys[desk_key_id] = desk_auth_key
        cluster.state.authorized_keys.add(desk_key_id)

        snap_root = (
            sandbox.home
            / "snap"
            / "telegram-desktop"
            / "6110"
            / ".local"
            / "share"
            / "TelegramDesktop"
        )
        write_tdata(
            snap_root / "tdata",
            accounts=[TdataAccount(user_id=2002, main_dc=1, dc_keys={1: desk_auth_key})],
            passcode=tdata_passcode.encode("utf-8"),
            suffix="s",
        )

        with PtySession(
            [
                str(tdl_bin),
                "-n",
                "desk_acc",
                "login",
                "-T",
                "desktop",
                "-d",
                str(snap_root),
                "-p",
                tdata_passcode,
            ],
            env=qr_env,
            cwd=sandbox.workdir,
            cols=100,
            rows=28,
        ) as pty_desk:
            pty_desk.read_until("2002", timeout=10.0)
            pty_desk.drain(idle_ms=80.0, max_s=0.4)
            pty_desk.send_key("Enter")
            pty_desk.read_until(re.compile(r"logout", re.IGNORECASE), timeout=10.0)
            pty_desk.drain(idle_ms=80.0, max_s=0.4)
            pty_desk.send("n\r")
            rc_desk = pty_desk.wait(timeout=10.0)
            out_desk = pty_desk.raw_output.decode("utf-8", errors="replace")
            assert rc_desk == 0, f"tdata import failed ({rc_desk}):\n{out_desk}"

        assert tdata_passcode not in out_desk

        # 3. Verify account ls lists both accounts and storage permissions are strict 0600.
        acct_res = runner.run(["account", "ls", "--json"], env=qr_env, check=True)
        assert "qr_acc" in acct_res.stdout
        assert "desk_acc" in acct_res.stdout

        dbs = find_sqlite_dbs(sandbox)
        assert dbs
        for db in dbs:
            assert_mode_secure(db, expected_file_mode=0o600, expected_dir_mode=0o700)

        # 4. Logout qr_acc and verify desk_acc remains operational while qr_acc is revoked.
        cluster.state.audit_log.clear()
        runner.run(["-n", "qr_acc", "logout"], env=qr_env, check=True)
        assert any(e.rpc_name == "auth.logOut" for e in cluster.state.audit_log)

        runner.run(["-n", "desk_acc", "chat", "ls", "-o", "json"], env=qr_env, check=True)
        res_revoked = runner.run(["-n", "qr_acc", "chat", "ls", "-o", "json"], env=qr_env)
        assert res_revoked.returncode != 0

    assert_no_secrets_in_tree(sandbox.root, [qr_2fa_secret, tdata_passcode])
