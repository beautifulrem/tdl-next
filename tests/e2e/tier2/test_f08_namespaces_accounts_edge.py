"""Feature F08 (Tier 2): Namespace validation, unreachable logout, relogin, and concurrency."""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import MockUser, MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster, free_tcp_port, login

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def test_f08_t2_empty_and_path_traversal_namespace_names_rejected(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    sentinel = sandbox.workdir / "escape_ns"
    assert not sentinel.exists()

    for bad_ns in ("", "../escape_ns", "a/b\\c"):
        res = runner.run(["-n", bad_ns, "account", "ls"], input_text="")
        assert res.returncode != 0, f"Expected bad namespace {bad_ns!r} to be rejected"
        assert not sentinel.exists()


def test_f08_t2_logout_unauthenticated_namespace_returns_clean_error(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    res = runner.run(["-n", "ghost", "logout"], input_text="")
    assert res.returncode != 0
    combined = (res.stdout + res.stderr).lower()
    assert "panicked at" not in combined
    assert len(combined.strip()) > 0


def test_f08_t2_logout_when_server_unreachable_clears_local_session(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        bootstrap_authenticated_cluster(runner, cluster, ns="offline_ns", pty=True)
        env = cluster.dc_map_env()

    # A released cluster returns its daemon to the pool still listening, so aim the
    # logout at a port nothing listens on to make the connection fail outright.
    offline_env = {**env, "TDLN_MTPROTO_ENDPOINT": f"127.0.0.1:{free_tcp_port()}"}
    res = runner.run(["-n", "offline_ns", "logout"], env=offline_env, timeout=10.0)
    res.assert_ok()
    assert res.duration_s < 5.0, (
        f"logout against a refused port took {res.duration_s:.1f}s"
    )
    assert "local only" in res.stdout, (
        f"Expected a local-only logout, got:\n{res.stdout}"
    )
    assert "Telegram session ended" not in res.stdout
    assert "local data removed" in res.stdout
    assert "panicked at" not in res.stderr.lower()

    # The namespace is gone and the database is still readable.
    acct_res = runner.run(["account", "ls", "--json"]).assert_ok()
    assert "offline_ns" not in acct_res.stdout
    assert acct_res.json() == []


def test_f08_t2_namespace_relogin_rejected_while_signed_in(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        cluster.state.self_user = MockUser(
            id=1001, username="user1", phone="8613800000011"
        )
        login(runner, cluster, ns="reuse", phone="+8613800000011", pty=True).assert_ok()

        cluster.state.self_user = MockUser(
            id=2002, username="user2", phone="8613800000022"
        )
        relogin = runner.run(
            ["-n", "reuse", "login", "-T", "code"],
            input_text="+8613800000022\n",
            env=cluster.dc_map_env(),
        )
        relogin.assert_exit(2)
        assert "already signed in" in relogin.stderr
        assert "phone number" not in relogin.stderr.lower()
        assert "phone number" not in relogin.stdout.lower()

        res = runner.run(["account", "ls", "--json"]).assert_ok()
        parsed = res.json()
        assert "user1" in res.stdout or "1001" in res.stdout
        assert "user2" not in res.stdout and "2002" not in res.stdout
        if isinstance(parsed, list):
            reuse_rows = [
                row
                for row in parsed
                if isinstance(row, dict)
                and (row.get("namespace") or row.get("ns") or row.get("name"))
                == "reuse"
            ]
            assert len(reuse_rows) == 1


def test_f08_t2_concurrent_operations_across_distinct_namespaces(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        bootstrap_authenticated_cluster(runner, cluster, ns="ns1", pty=True)
        env = cluster.dc_map_env()
        cluster.state.self_user = MockUser(
            id=2002, username="user_ns2", phone="8613800000002"
        )
        bootstrap_authenticated_cluster(
            runner, cluster, ns="ns2", phone="+8613800000002", pty=True
        )

        p1 = runner.spawn(["-n", "ns1", "chat", "ls", "-o", "json"], env=env)
        p2 = runner.spawn(["-n", "ns2", "chat", "ls", "-o", "json"], env=env)

        out1, err1 = p1.communicate(timeout=15.0)
        out2, err2 = p2.communicate(timeout=15.0)

        assert p1.returncode == 0, f"ns1 failed: {err1.decode(errors='replace')}"
        assert p2.returncode == 0, f"ns2 failed: {err2.decode(errors='replace')}"
        assert "testchannel" in out1.decode("utf-8", errors="replace")
        assert "testchannel" in out2.decode("utf-8", errors="replace")
