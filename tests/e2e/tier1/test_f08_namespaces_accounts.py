"""Feature F08 (Tier 1): Multi-account namespaces & account management (`-n`, `account ls`, `logout`)."""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import MockUser, MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster, login

if TYPE_CHECKING:
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1


def test_f08_t1_namespace_flag_and_tdl_ns_env_isolation(
    runner: TdlRunner,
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
        assert {row["namespace"]: row["user_id"] for row in res.json()} == {
            "work": 1001,
            "personal": 2002,
        }


def test_f08_t1_account_ls_table_json_and_jsonl_formats(
    runner: TdlRunner,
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

        rows = runner.run(["account", "ls", "--json"]).assert_ok().json()
        assert {r["namespace"]: r["user_id"] for r in rows} == {
            "default": 1001,
            "alpha": 2002,
        }
        assert len(rows) == 2
        assert runner.run(["account", "ls", "--jsonl"]).assert_ok().jsonl() == rows


@pytest.mark.parametrize(
    ("args", "removed", "sibling", "remaining_id"),
    [
        (["-n", "work", "logout"], "work", "personal", 2002),
        (["logout", "personal", "--json"], "personal", "work", 1001),
    ],
    ids=["active-flag", "non-active-positional"],
)
def test_f08_t1_logout_revokes_remote_and_preserves_sibling(
    runner: TdlRunner, args: list[str], removed: str, sibling: str, remaining_id: int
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
        env = cluster.dc_map_env()
        res = runner.run(args, env=env).assert_ok()
        if "--json" in args:
            payload = res.json()
            assert payload["remote_logged_out"] is True
            assert payload["local_purged"] is True
        assert cluster.state.rpc_names.count("auth.logOut") == 1

        rows = runner.run(["account", "ls", "--json"]).assert_ok().json()
        assert [(row["namespace"], row["user_id"]) for row in rows] == [
            (sibling, remaining_id)
        ]
        runner.run(["-n", sibling, "chat", "ls", "-o", "json"], env=env).assert_ok()
        unauth = runner.run(
            ["-n", removed, "chat", "ls", "-o", "json"], env=env
        ).assert_exit(3)
        assert unauth.stdout == ""
        assert unauth.stderr.strip()


def test_f08_t1_cli_ns_flag_overrides_tdl_ns_env(
    runner: TdlRunner,
) -> None:
    with MultiDcMockCluster() as cluster:
        login(
            runner, cluster, ns="flag_ns", env={"TDLN_NS": "env_ns"}, pty=True
        ).assert_ok()

        res = runner.run(["account", "ls", "--json"]).assert_ok()
        assert [row["namespace"] for row in res.json()] == ["flag_ns"]


def test_f08_t1_empty_account_ls_succeeds_cleanly(
    runner: TdlRunner,
) -> None:
    res = runner.run(["account", "ls", "--json"]).assert_ok()
    assert res.json() == []
