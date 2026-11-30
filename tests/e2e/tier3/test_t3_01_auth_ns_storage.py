"""Tier 3 Pair 1: Auth (code/2FA, QR, tdata) + Namespaces (`-n`, `TDLN_NS`) + Keychain/0600 Storage."""

from __future__ import annotations

import re
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import TdataAccount, write_tdata
from harness.mock_dc_client import MockUser, MultiDcMockCluster
from harness.pty_driver import PtySession
from helpers_cluster import seed_file, sha256_file
from helpers_state import (
    assert_mode_secure,
    assert_no_secrets_in_tree,
    find_sqlite_dbs,
    headless_env,
    inspect_sqlite_wal_and_integrity,
    login_via_code_pty,
)
from helpers_media import non_part_files

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier3


@pytest.mark.feature("F05", "F08", "F09", "F22")
def test_t3_code_login_two_namespaces_0600_headless_isolation(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """Two-namespace phone+2FA/code login under headless 0600 storage with isolated logout."""
    secret_2fa = "work-2fa-secret-1"
    with MultiDcMockCluster() as cluster:
        cluster.state.require_2fa = True
        cluster.state.self_user = MockUser(id=1001, username="work_u", phone="8613800000001")
        rc1, out1 = login_via_code_pty(
            tdl_bin,
            sandbox,
            cluster,
            phone="+8613800000001",
            password=secret_2fa,
            ns="work",
            extra_env={"DBUS_SESSION_BUS_ADDRESS": ""},
        )
        assert rc1 == 0, f"work login with 2FA failed ({rc1}):\n{out1}"

        cluster.state.require_2fa = False
        cluster.state.self_user = MockUser(id=2002, username="pers_u", phone="8613800000002")
        rc2, out2 = login_via_code_pty(
            tdl_bin,
            sandbox,
            cluster,
            phone="+8613800000002",
            ns="personal",
            extra_env={"DBUS_SESSION_BUS_ADDRESS": ""},
        )
        assert rc2 == 0, f"personal login failed ({rc2}):\n{out2}"

        acct_res = runner.run(["account", "ls", "--json"], env=headless_env(sandbox)).assert_ok()
        assert "work" in acct_res.stdout and "personal" in acct_res.stdout

        dbs = find_sqlite_dbs(sandbox)
        storage_files: list[Path] = []
        for root in (
            sandbox.xdg_data,
            sandbox.xdg_config,
            sandbox.xdg_state,
            sandbox.home / ".tdl-next",
        ):
            if not root.exists():
                continue
            for p in root.rglob("*"):
                if p.is_file() and not p.is_symlink() and not p.name.endswith(("-wal", "-shm", "-journal")):
                    storage_files.append(p)

        assert dbs or storage_files, "Expected headless credential/session storage files"
        for db in dbs:
            assert_mode_secure(db, expected_file_mode=0o600, expected_dir_mode=0o700)
        for fpath in storage_files:
            assert_mode_secure(fpath, expected_file_mode=0o600, expected_dir_mode=0o700)

        auth_key_hexes = [ak.hex() for ak in cluster.state.auth_keys.values()]
        for leaked in (secret_2fa, *auth_key_hexes):
            assert leaked not in out1
            assert leaked not in out2
        assert_no_secrets_in_tree(sandbox.root, [secret_2fa, *auth_key_hexes])

        runner.run(
            ["-n", "work", "logout"],
            env=headless_env(sandbox, cluster.dc_map_env()),
        ).assert_ok()
        assert any(e.rpc_name == "auth.logOut" for e in cluster.state.audit_log)

        pers_chat = runner.run(
            ["-n", "personal", "chat", "ls", "-o", "json"],
            env=headless_env(sandbox, cluster.dc_map_env()),
        ).assert_ok()
        assert "2001" in pers_chat.stdout or "testchannel" in pers_chat.stdout

        work_chat = runner.run(
            ["-n", "work", "chat", "ls", "-o", "json"],
            env=headless_env(sandbox, cluster.dc_map_env()),
        )
        assert work_chat.returncode != 0
        work_err = (work_chat.stdout + work_chat.stderr).lower()
        assert any(
            tok in work_err
            for tok in ("auth", "login", "session", "account", "unauthorized", "not logged")
        ), f"Expected auth failure for logged-out namespace, got:\n{work_err}"


@pytest.mark.feature("F06", "F07", "F08", "F09", "F10")
def test_t3_qr_and_tdata_login_into_distinct_namespaces_sqlite_wal(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """QR login (DC migration) + passcode tdata import into separate namespaces use 0600 SQLite WAL."""
    passcode = "tdata-pass-99"
    tg_root = sandbox.workdir / "tg_desktop"
    write_tdata(
        tg_root / "tdata",
        accounts=[TdataAccount(user_id=556677, main_dc=2)],
        passcode=passcode.encode("utf-8"),
        suffix="s",
    )

    with MultiDcMockCluster() as cluster:
        cluster.state.qr_migrate_dc = 2
        cluster.state.qr_polls_before_success = 1
        qr_argv = [str(tdl_bin), "-n", "qrns", "login", "-T", "qr"]
        with PtySession(
            qr_argv,
            env=headless_env(sandbox, cluster.dc_map_env()),
            cwd=sandbox.workdir,
            cols=80,
            rows=40,
        ) as pty_sess:
            rc_qr = pty_sess.wait(timeout=15.0)
            qr_out = pty_sess.raw_output.decode("utf-8", errors="replace")
            assert rc_qr == 0, f"QR login failed ({rc_qr}):\n{qr_out}"

        rpcs = {e.rpc_name for e in cluster.state.audit_log}
        assert "auth.exportLoginToken" in rpcs
        assert "auth.importLoginToken" in rpcs

        tdata_argv = [
            str(tdl_bin),
            "-n",
            "tdatans",
            "login",
            "-T",
            "desktop",
            "-d",
            str(tg_root),
            "-p",
            passcode,
        ]
        with PtySession(
            tdata_argv,
            env=headless_env(sandbox),
            cwd=sandbox.workdir,
            cols=100,
            rows=28,
        ) as pty_sess:
            pty_sess.read_until("556677", timeout=10.0)
            pty_sess.drain(idle_ms=60.0, max_s=0.3)
            pty_sess.send_key("Enter")
            pty_sess.read_until(re.compile(r"logout", re.IGNORECASE), timeout=10.0)
            pty_sess.drain(idle_ms=60.0, max_s=0.3)
            pty_sess.send("n\r")
            rc_tdata = pty_sess.wait(timeout=10.0)
            tdata_out = pty_sess.raw_output.decode("utf-8", errors="replace")
            assert rc_tdata == 0, f"tdata login failed ({rc_tdata}):\n{tdata_out}"

        assert passcode not in tdata_out

    acct_res = runner.run(
        ["account", "ls", "--jsonl"], env=headless_env(sandbox)
    ).assert_ok()
    rows = acct_res.jsonl()
    assert len(rows) >= 2
    assert "qrns" in acct_res.stdout and "tdatans" in acct_res.stdout

    dbs = find_sqlite_dbs(sandbox)
    assert dbs, "Expected SQLite DBs after QR and tdata login"
    for db in dbs:
        assert_mode_secure(db, expected_file_mode=0o600, expected_dir_mode=0o700)
        journal_mode, integrity = inspect_sqlite_wal_and_integrity(db)
        assert journal_mode == "wal"
        assert integrity == "ok"

    assert_no_secrets_in_tree(sandbox.root, [passcode])


@pytest.mark.feature("F05", "F08", "F19")
def test_t3_cli_ns_flag_overrides_tdl_ns_env_across_auth_and_dl(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """`-n flag_ns` overrides `TDLN_NS=env_ns` for both login and subsequent media download."""
    out_dir = sandbox.workdir / "ns_dl_out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        _, expected_sha = seed_file(
            cluster,
            file_id=30101,
            dc_id=2,
            size=65_536,
            seed=301,
            msg_id=11,
            file_name="ns_override.bin",
        )
        rc, out = login_via_code_pty(
            tdl_bin,
            sandbox,
            cluster,
            ns="flag_ns",
            extra_env={"DBUS_SESSION_BUS_ADDRESS": "", "TDLN_NS": "env_ns"},
        )
        assert rc == 0, f"login -n flag_ns failed ({rc}):\n{out}"

        dl_env = headless_env(sandbox, {**cluster.dc_map_env(), "TDLN_NS": "env_ns"})
        runner.run(
            ["-n", "flag_ns", "dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir)],
            env=dl_env,
            check=True,
        )
        files = non_part_files(out_dir)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha

        acct_res = runner.run(["account", "ls", "--json"], env=headless_env(sandbox)).assert_ok()
        assert "flag_ns" in acct_res.stdout
        assert "env_ns" not in acct_res.stdout

        env_ns_chat = runner.run(["chat", "ls", "-o", "json"], env=dl_env)
        assert env_ns_chat.returncode != 0
