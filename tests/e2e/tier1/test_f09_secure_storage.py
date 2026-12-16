"""Feature F09 (Tier 1): Secure credential & session storage (`keyring` / `0600` fallback)."""

from __future__ import annotations

from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import TdataAccount, write_tdata
from harness.mock_dc_client import MultiDcMockCluster
from harness.pty_driver import PtySession
from helpers_cluster import bootstrap_authenticated_cluster, login
from helpers_pty import finish_desktop_import
from helpers_state import assert_no_secrets_in_tree, assert_storage_modes

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1


def test_f09_t1_headless_fallback_creates_0700_dir_and_0600_files(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        login(runner, cluster, pty=True).assert_ok()

        assert_storage_modes(sandbox)


def test_f09_t1_session_persists_and_authenticates_across_process_restart(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        bootstrap_authenticated_cluster(runner, cluster, ns="sec_ns", pty=True)
        env = cluster.dc_map_env()
        chat_res = runner.run(
            ["-n", "sec_ns", "chat", "ls", "-o", "json"],
            env=sandbox.env(env),
        ).assert_ok()
        assert any(
            row["id"] == 2001 and row["username"] == "testchannel"
            for row in chat_res.json()
        )
        assert "messages.getDialogs" in cluster.state.rpc_names


def test_f09_t1_zero_secrets_in_stdout_stderr_and_debug_logs(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    secret_2fa = "2FA_SECRET_XYZ"
    tdata_pass = "tdata-super-pass"

    with MultiDcMockCluster() as cluster:
        cluster.state.require_2fa = True
        code_out = (
            login(
                runner,
                cluster,
                password=secret_2fa,
                extra_args=["--debug"],
                pty=True,
            )
            .assert_ok()
            .stdout
        )
        auth_key_hexes = [ak.hex() for ak in cluster.state.auth_keys.values()]

    tg_root = sandbox.workdir / "tg_secret"
    write_tdata(
        tg_root / "tdata",
        accounts=[TdataAccount(user_id=665544, main_dc=2)],
        passcode=tdata_pass.encode("utf-8"),
        suffix="s",
    )
    argv = [
        str(tdl_bin),
        "-n",
        "desk_sec",
        "--debug",
        "login",
        "-T",
        "desktop",
        "-d",
        str(tg_root),
        "-p",
        tdata_pass,
    ]
    with PtySession(argv, env=sandbox.env(), cwd=sandbox.workdir) as pty_sess:
        pty_sess.read_until("665544", timeout=10.0)
        pty_sess.drain(idle_ms=80.0, max_s=0.4)
        desk_out = finish_desktop_import(pty_sess)

    for leaked in (secret_2fa, tdata_pass, *auth_key_hexes):
        assert leaked not in code_out
        assert leaked not in desk_out

    assert_no_secrets_in_tree(sandbox.root, [secret_2fa, tdata_pass])
    for log_path in sandbox.root.rglob("*.log"):
        if log_path.is_file() and not log_path.is_symlink():
            log_text = log_path.read_text(encoding="utf-8", errors="replace")
            for ak_hex in auth_key_hexes:
                assert ak_hex not in log_text


def test_f09_t1_logout_purges_stored_credentials(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        bootstrap_authenticated_cluster(runner, cluster, ns="purge_ns", pty=True)
        env = cluster.dc_map_env()
        runner.run(["-n", "purge_ns", "chat", "ls", "-o", "json"], env=env).assert_ok()

        runner.run(["-n", "purge_ns", "logout"], env=env).assert_ok()

        after_res = runner.run(["-n", "purge_ns", "chat", "ls", "-o", "json"], env=env)
        after_res.assert_exit(3)
        assert after_res.stdout == ""
        assert after_res.stderr.strip()
        assert runner.run(["account", "ls", "--json"]).assert_ok().json() == []

        auth_key_hexes = [ak.hex() for ak in cluster.state.auth_keys.values()]
        assert_no_secrets_in_tree(sandbox.root, auth_key_hexes)


def test_f09_t1_doctor_reports_storage_and_keyring_status(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    # The closed local endpoint keeps doctor's DC probe off real Telegram DCs.
    env = sandbox.env({"TDLN_MTPROTO_ENDPOINT": "127.0.0.1:9"})
    res = runner.run(["doctor", "--json"], env=env).assert_ok()
    payload = res.json()
    assert payload["storage"]["integrity_check"].lower() == "ok"
    assert payload["storage"]["journal_mode"].lower() == "wal"
    assert payload["storage"]["db_strict_perms_ok"] is True
    assert payload["secrets"]["active_backend"] == "encrypted_file"
    assert payload["secrets"]["stored_accounts_count"] == 0
    assert payload["secrets"]["store_error"] is None
