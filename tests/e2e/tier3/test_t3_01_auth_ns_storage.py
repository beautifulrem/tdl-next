"""Tier 3 Pair 1: Auth (code/2FA, QR, tdata) + Namespaces (`-n`, `TDLN_NS`) + Keychain/0600 Storage."""

from __future__ import annotations

from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import TdataAccount, write_tdata
from harness.mock_dc_client import MockUser, MultiDcMockCluster
from harness.pty_driver import PtySession
from helpers_cluster import login, seed_file, sha256_file
from helpers_media import non_part_files
from helpers_pty import finish_desktop_import
from helpers_state import (
    assert_mode_secure,
    assert_no_secrets_in_tree,
    assert_storage_modes,
    find_sqlite_dbs,
    inspect_sqlite_wal_and_integrity,
)

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier3


def test_t3_code_login_two_namespaces_0600_headless_isolation(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """Two-namespace phone+2FA/code login under headless 0600 storage with isolated logout."""
    secret_2fa = "work-2fa-secret-1"
    with MultiDcMockCluster() as cluster:
        cluster.state.require_2fa = True
        cluster.state.self_user = MockUser(
            id=1001, username="work_u", phone="8613800000001"
        )
        out1 = (
            login(
                runner,
                cluster,
                ns="work",
                phone="+8613800000001",
                password=secret_2fa,
                pty=True,
            )
            .assert_ok()
            .stdout
        )

        cluster.state.require_2fa = False
        cluster.state.self_user = MockUser(
            id=2002, username="pers_u", phone="8613800000002"
        )
        out2 = (
            login(
                runner,
                cluster,
                ns="personal",
                phone="+8613800000002",
                pty=True,
            )
            .assert_ok()
            .stdout
        )

        accounts = runner.run(["account", "ls", "--json"]).assert_ok().json()
        assert {row["namespace"]: row["user_id"] for row in accounts} == {
            "work": 1001,
            "personal": 2002,
        }
        assert_storage_modes(sandbox)

        auth_key_hexes = [ak.hex() for ak in cluster.state.auth_keys.values()]
        for leaked in (secret_2fa, *auth_key_hexes):
            assert leaked not in out1
            assert leaked not in out2
        assert_no_secrets_in_tree(sandbox.root, [secret_2fa, *auth_key_hexes])

        runner.run(
            ["-n", "work", "logout"],
            env=sandbox.env(cluster.dc_map_env()),
        ).assert_ok()
        assert "auth.logOut" in cluster.state.rpc_names

        pers_chat = runner.run(
            ["-n", "personal", "chat", "ls", "-o", "json"],
            env=sandbox.env(cluster.dc_map_env()),
        ).assert_ok()
        assert any(
            row["id"] == 2001 and row["username"] == "testchannel"
            for row in pers_chat.json()
        )

        work_chat = runner.run(
            ["-n", "work", "chat", "ls", "-o", "json"],
            env=cluster.dc_map_env(),
        ).assert_exit(3)
        assert "not logged in for namespace 'work'" in work_chat.stderr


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
            env=sandbox.env(cluster.dc_map_env()),
            cwd=sandbox.workdir,
            cols=80,
            rows=40,
        ) as pty_sess:
            rc_qr = pty_sess.wait(timeout=15.0)
            qr_out = pty_sess.raw_output.decode("utf-8", errors="replace")
            assert rc_qr == 0, f"QR login failed ({rc_qr}):\n{qr_out}"

        rpcs = set(cluster.state.rpc_names)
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
            env=sandbox.env(),
            cwd=sandbox.workdir,
            cols=100,
            rows=28,
        ) as pty_sess:
            pty_sess.read_until("556677", timeout=10.0)
            pty_sess.drain(idle_ms=60.0, max_s=0.3)
            tdata_out = finish_desktop_import(pty_sess)

        assert passcode not in tdata_out

    acct_res = runner.run(["account", "ls", "--jsonl"], env=sandbox.env()).assert_ok()
    rows = acct_res.jsonl()
    assert sorted(row["namespace"] for row in rows) == ["qrns", "tdatans"]

    dbs = find_sqlite_dbs(sandbox)
    assert dbs, "Expected SQLite DBs after QR and tdata login"
    for db in dbs:
        assert_mode_secure(db)
        assert inspect_sqlite_wal_and_integrity(db) == ("wal", "ok")

    assert_no_secrets_in_tree(sandbox.root, [passcode])


def test_t3_cli_ns_flag_overrides_tdl_ns_env_across_auth_and_dl(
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
            size=65_536,
            seed=301,
            file_name="ns_override.bin",
        )
        login(
            runner, cluster, ns="flag_ns", env={"TDLN_NS": "env_ns"}, pty=True
        ).assert_ok()

        dl_env = sandbox.env({**cluster.dc_map_env(), "TDLN_NS": "env_ns"})
        runner.run(
            ["-n", "flag_ns", "dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir)],
            env=dl_env,
            check=True,
        )
        files = non_part_files(out_dir)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha

        acct_res = runner.run(
            ["account", "ls", "--json"], env=sandbox.env()
        ).assert_ok()
        assert [row["namespace"] for row in acct_res.json()] == ["flag_ns"]

        env_ns_chat = runner.run(["chat", "ls", "-o", "json"], env=dl_env)
        env_ns_chat.assert_exit(3)
        assert "not logged in for namespace 'env_ns'" in env_ns_chat.stderr
