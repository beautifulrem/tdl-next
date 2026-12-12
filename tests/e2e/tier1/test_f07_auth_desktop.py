"""Feature F07 (Tier 1): Auth via Telegram Desktop `tdata` import + passcode + logout."""

from __future__ import annotations

import re
import secrets
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import TdataAccount, tdesktop_file_key, write_tdata
from harness.pty_driver import PtySession
from helpers_state import assert_no_secrets_in_tree

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1


def test_f07_t1_import_unencrypted_tdata_explicit_dir(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    tg_root = sandbox.workdir / "tg"
    tdata_dir = tg_root / "tdata"
    write_tdata(
        tdata_dir,
        accounts=[TdataAccount(user_id=112233, main_dc=2)],
        passcode=b"",
        suffix="s",
    )

    argv = [str(tdl_bin), "login", "-T", "desktop", "-d", str(tg_root)]
    with PtySession(
        argv, env=sandbox.env(), cwd=sandbox.workdir, cols=100, rows=28
    ) as pty_sess:
        pty_sess.read_until("112233", timeout=10.0)
        pty_sess.drain(idle_ms=80.0, max_s=0.4)
        pty_sess.send_key("Enter")
        pty_sess.read_until(re.compile(r"logout", re.IGNORECASE), timeout=10.0)
        pty_sess.drain(idle_ms=80.0, max_s=0.4)
        pty_sess.send("n\r")
        rc = pty_sess.wait(timeout=10.0)
        output = pty_sess.raw_output.decode("utf-8", errors="replace")
        assert rc == 0, f"tdata import failed ({rc}):\n{output}"
        assert pty_sess.slave_termios_is_canonical_echo() is True

    assert "112233" in output
    assert (tdata_dir / f"{tdesktop_file_key('data')}s").is_file()


def test_f07_t1_import_passcode_protected_tdata(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    passcode = "my-pass-123"
    tg_root = sandbox.workdir / "tg_pass"
    write_tdata(
        tg_root / "tdata",
        accounts=[TdataAccount(user_id=445566, main_dc=2)],
        passcode=passcode.encode("utf-8"),
        suffix="s",
    )

    # Default login type is desktop even when -T is omitted
    argv = [str(tdl_bin), "login", "-d", str(tg_root), "-p", passcode]
    with PtySession(
        argv, env=sandbox.env(), cwd=sandbox.workdir, cols=100, rows=28
    ) as pty_sess:
        pty_sess.read_until("445566", timeout=10.0)
        pty_sess.drain(idle_ms=80.0, max_s=0.4)
        pty_sess.send_key("Enter")
        pty_sess.read_until(re.compile(r"logout", re.IGNORECASE), timeout=10.0)
        pty_sess.drain(idle_ms=80.0, max_s=0.4)
        pty_sess.send("n\r")
        rc = pty_sess.wait(timeout=10.0)
        output = pty_sess.raw_output.decode("utf-8", errors="replace")
        assert rc == 0, f"passcode tdata import failed ({rc}):\n{output}"

    assert passcode not in output
    assert_no_secrets_in_tree(sandbox.root, [passcode])
    acct_res = runner.run(["account", "ls", "--json"]).assert_ok()
    assert "default" in acct_res.stdout


def test_f07_t1_import_tdata_direct_tdata_path_and_binary_path(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    tg_root = sandbox.workdir / "tg2"
    tdata_dir = tg_root / "tdata"
    write_tdata(
        tdata_dir,
        accounts=[TdataAccount(user_id=334455, main_dc=2)],
        passcode=b"",
        suffix="s",
    )
    binary_stub = tg_root / "Telegram"
    binary_stub.write_bytes(b"#!/bin/sh\n")

    for target_arg in (tdata_dir, binary_stub):
        ns = f"ns_{target_arg.name}"
        argv = [str(tdl_bin), "-n", ns, "login", "-T", "desktop", "-d", str(target_arg)]
        with PtySession(
            argv, env=sandbox.env(), cwd=sandbox.workdir, cols=100, rows=28
        ) as pty_sess:
            pty_sess.read_until("334455", timeout=10.0)
            pty_sess.drain(idle_ms=80.0, max_s=0.4)
            pty_sess.send_key("Enter")
            pty_sess.read_until(re.compile(r"logout", re.IGNORECASE), timeout=10.0)
            pty_sess.drain(idle_ms=80.0, max_s=0.4)
            pty_sess.send("n\r")
            rc = pty_sess.wait(timeout=10.0)
            assert rc == 0


def test_f07_t1_import_tdata_multi_account_selection(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    tg_root = sandbox.workdir / "tg_multi"
    write_tdata(
        tg_root / "tdata",
        accounts=[
            TdataAccount(
                user_id=10001, main_dc=1, dc_keys={1: secrets.token_bytes(256)}
            ),
            TdataAccount(
                user_id=10002, main_dc=2, dc_keys={2: secrets.token_bytes(256)}
            ),
        ],
        passcode=b"",
        suffix="s",
    )

    argv = [str(tdl_bin), "login", "-T", "desktop", "-d", str(tg_root)]
    with PtySession(
        argv, env=sandbox.env(), cwd=sandbox.workdir, cols=100, rows=28
    ) as pty_sess:
        pty_sess.read_until("10001", timeout=10.0)
        pty_sess.drain(idle_ms=80.0, max_s=0.4)
        pty_sess.send_key("Down")
        pty_sess.send_key("Enter")
        pty_sess.read_until(re.compile(r"logout", re.IGNORECASE), timeout=10.0)
        pty_sess.drain(idle_ms=80.0, max_s=0.4)
        pty_sess.send("n\r")
        rc = pty_sess.wait(timeout=10.0)
        output = pty_sess.raw_output.decode("utf-8", errors="replace")
        assert rc == 0, f"multi-account tdata selection failed ({rc}):\n{output}"

    accounts = runner.run(["account", "ls", "--json"]).assert_ok().json()
    assert isinstance(accounts, list) and len(accounts) == 1, f"accounts={accounts!r}"
    assert accounts[0]["user_id"] == 10002, (
        f"Expected second account 10002, got {accounts[0]!r}"
    )
    assert accounts[0]["home_dc"] == 2, (
        f"Expected DC 2 for account 10002, got {accounts[0]!r}"
    )


def test_desktop_import_rejects_a_replaced_selection(
    tdl_bin: Path, runner: TdlRunner, sandbox: Sandbox
) -> None:
    tdata = sandbox.workdir / "changing" / "tdata"

    def seed(second_user: int) -> None:
        write_tdata(
            tdata,
            accounts=[
                TdataAccount(
                    user_id=uid, main_dc=1, dc_keys={1: secrets.token_bytes(256)}
                )
                for uid in (10001, second_user)
            ],
            passcode=b"",
            suffix="s",
        )

    seed(10002)
    argv = [str(tdl_bin), "login", "-T", "desktop", "-d", str(tdata)]
    with PtySession(
        argv, env=sandbox.env(), cwd=sandbox.workdir, cols=100, rows=28
    ) as session:
        session.read_until("10002", timeout=10.0)
        session.send_key("Down")
        session.send_key("Enter")
        session.read_until(re.compile(r"logout", re.IGNORECASE), timeout=10.0)
        seed(10003)
        selected = tdata / f"{tdesktop_file_key('data#2')}s"
        replacement = selected.read_bytes()
        session.send("y\r")
        assert session.wait(timeout=10.0) != 0
        assert b"changed" in session.raw_output
    assert selected.read_bytes() == replacement
    assert runner.run(["account", "ls", "--json"]).assert_ok().json() == []


def test_f07_t1_import_tdata_with_desktop_logout_removes_key_file(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    tg_root = sandbox.workdir / "tg_logout"
    tdata_dir = tg_root / "tdata"
    write_tdata(
        tdata_dir,
        accounts=[TdataAccount(user_id=998877, main_dc=2)],
        passcode=b"",
        suffix="s",
    )
    key_prefix = tdesktop_file_key("data")
    key_file = tdata_dir / f"{key_prefix}s"
    assert key_file.is_file()

    argv = [str(tdl_bin), "login", "-T", "desktop", "-d", str(tg_root)]
    with PtySession(
        argv, env=sandbox.env(), cwd=sandbox.workdir, cols=100, rows=28
    ) as pty_sess:
        pty_sess.read_until("998877", timeout=10.0)
        pty_sess.drain(idle_ms=80.0, max_s=0.4)
        pty_sess.send_key("Enter")
        pty_sess.read_until(re.compile(r"logout", re.IGNORECASE), timeout=10.0)
        pty_sess.drain(idle_ms=80.0, max_s=0.4)
        pty_sess.send("y\r")
        rc = pty_sess.wait(timeout=10.0)
        output = pty_sess.raw_output.decode("utf-8", errors="replace")
        assert rc == 0, f"tdata import + logout failed ({rc}):\n{output}"

    assert not key_file.exists(), f"Expected desktop key file {key_file} to be removed"
    acct_res = runner.run(["account", "ls", "--json"]).assert_ok()
    assert "default" in acct_res.stdout
