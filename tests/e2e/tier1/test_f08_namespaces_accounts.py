"""Feature F08 (Tier 1): Multi-account namespaces & account management (`-n`, `account ls`, `logout`)."""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import MockUser, MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster, login

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1


def test_f08_t1_namespace_flag_and_tdl_ns_env_isolation(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        cluster.state.self_user = MockUser(
            id=1001, username="work_u", phone="8613800000001"
        )
        login(runner, cluster, ns="work", phone="+8613800000001", pty=True).assert_ok()

        cluster.state.self_user = MockUser(
            id=2002, username="pers_u", phone="8613800000002"
        )
        login(
            runner,
            cluster,
            phone="+8613800000002",
            env={"TDLN_NS": "personal"},
            pty=True,
        ).assert_ok()

        res = runner.run(["account", "ls", "--json"]).assert_ok()
        data = res.json()
        serialized = res.stdout
        assert "work" in serialized
        assert "personal" in serialized
        assert isinstance(data, (list, dict))
        if isinstance(data, list):
            namespaces = {
                str(item.get("namespace") or item.get("ns") or item.get("name"))
                for item in data
                if isinstance(item, dict)
            }
            assert {"work", "personal"}.issubset(namespaces)
            assert "default" not in namespaces


def test_f08_t1_account_ls_table_json_and_jsonl_formats(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        bootstrap_authenticated_cluster(runner, cluster, pty=True)
        cluster.state.self_user = MockUser(
            id=2002, username="alpha_u", phone="8613800000002"
        )
        bootstrap_authenticated_cluster(
            runner,
            cluster,
            ns="alpha",
            phone="+8613800000002",
            pty=True,
        )

        table_res = runner.run(["account", "ls"]).assert_ok()
        assert "default" in table_res.stdout
        assert "alpha" in table_res.stdout

        json_res = runner.run(["account", "ls", "--json"]).assert_ok()
        parsed_json = json_res.json()
        assert parsed_json is not None
        assert "default" in json_res.stdout and "alpha" in json_res.stdout

        jsonl_res = runner.run(["account", "ls", "--jsonl"]).assert_ok()
        rows = jsonl_res.jsonl()
        assert len(rows) >= 2
        joined = jsonl_res.stdout
        assert "default" in joined and "alpha" in joined


def test_f08_t1_logout_single_namespace_preserves_siblings(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        bootstrap_authenticated_cluster(runner, cluster, ns="work", pty=True)
        cluster.state.self_user = MockUser(
            id=2002, username="pers_u", phone="8613800000002"
        )
        bootstrap_authenticated_cluster(
            runner,
            cluster,
            ns="personal",
            phone="+8613800000002",
            pty=True,
        )

        runner.run(["-n", "work", "logout"], env=cluster.dc_map_env()).assert_ok()
        assert any(e.rpc_name == "auth.logOut" for e in cluster.state.audit_log)

        acct_res = runner.run(["account", "ls", "--json"]).assert_ok()
        assert "personal" in acct_res.stdout

        # Sibling namespace must still authenticate RPCs cleanly
        runner.run(
            ["-n", "personal", "chat", "ls", "-o", "json"], env=cluster.dc_map_env()
        ).assert_ok()

        # Logged-out namespace must no longer be authenticated
        unauth_res = runner.run(
            ["-n", "work", "chat", "ls", "-o", "json"], env=cluster.dc_map_env()
        )
        assert unauth_res.returncode != 0
        unauth_err = (unauth_res.stdout + unauth_res.stderr).lower()
        for parse_err in (
            "unknown flag",
            "unexpected argument",
            "unrecognized",
            "usage:",
        ):
            assert parse_err not in unauth_err, (
                f"Unexpected CLI parse failure: {unauth_err}"
            )
        assert any(
            w in unauth_err
            for w in (
                "auth",
                "login",
                "session",
                "account",
                "unauthorized",
                "not logged",
            )
        ), f"Expected auth/session failure after logout, got:\n{unauth_err}"


def test_f08_t1_positional_logout_non_active_namespace_revokes_remote(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        bootstrap_authenticated_cluster(runner, cluster, ns="work", pty=True)
        cluster.state.self_user = MockUser(
            id=2002, username="pers_u", phone="8613800000002"
        )
        bootstrap_authenticated_cluster(
            runner,
            cluster,
            ns="personal",
            phone="+8613800000002",
            pty=True,
        )

        cluster.clear_audit()
        # Positional NAMESPACE without -n: the engine is not bound to the active
        # session for that namespace, but logout must still revoke it remotely.
        res = runner.run(
            ["logout", "personal", "--json"], env=cluster.dc_map_env()
        ).assert_ok()
        payload = res.json()
        assert payload is not None
        assert payload.get("remote_logged_out") is True, payload
        assert payload.get("local_purged") is True, payload
        assert any(e.rpc_name == "auth.logOut" for e in cluster.state.audit_log), (
            "mock DC must record auth.logOut for positional non-active logout"
        )

        acct_res = runner.run(["account", "ls", "--json"]).assert_ok()
        assert "personal" not in acct_res.stdout
        assert "work" in acct_res.stdout


def test_f08_t1_cli_ns_flag_overrides_tdl_ns_env(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        login(
            runner, cluster, ns="flag_ns", env={"TDLN_NS": "env_ns"}, pty=True
        ).assert_ok()

        res = runner.run(["account", "ls", "--json"]).assert_ok()
        assert "flag_ns" in res.stdout
        assert "env_ns" not in res.stdout


def test_f08_t1_empty_account_ls_succeeds_cleanly(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    res = runner.run(["account", "ls", "--json"]).assert_ok()
    parsed = res.json()
    assert parsed == [] or parsed == {"accounts": []}
