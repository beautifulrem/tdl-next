from __future__ import annotations

import json
from typing import TYPE_CHECKING

import pytest
from harness.mock_mtproto import MockUser, MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster, seed_file

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def test_f22_t2_chat_export_short_batch_pagination_completes_without_drop_or_hang(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`chat export` handles short batches (<100 messages) cleanly without early stop or stall."""
    out_path = sandbox.workdir / "short_batch.json"

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        for mid in range(11, 16):
            seed_file(
                cluster,
                file_id=22100 + mid,
                dc_id=2,
                size=8_192,
                seed=250 + mid,
                msg_id=mid,
                file_name=f"batch_{mid}.bin",
                date=1700000000 + mid * 10,
            )

        runner.run(
            [
                "chat",
                "export",
                "-c",
                "testchannel",
                "-T",
                "id",
                "-i",
                "11,15",
                "--all",
                "-o",
                str(out_path),
            ],
            env=env,
            timeout=15.0,
            check=True,
        )

        data = json.loads(out_path.read_text(encoding="utf-8"))
        assert {m["id"] for m in data["messages"]} == {11, 12, 13, 14, 15}


def test_f22_t2_chat_users_partial_skip_on_chat_admin_required(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`chat users` skips admin-restricted participant buckets on CHAT_ADMIN_REQUIRED."""
    users_path = sandbox.workdir / "users_partial.json"

    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2001].participants.append(
            MockUser(
                id=1002,
                access_hash=222233330001,
                first_name="Alice",
                last_name="Member",
                username="alice",
                phone="15550001002",
                is_self=False,
            )
        )
        env = bootstrap_authenticated_cluster(runner, cluster)
        cluster.faults.inject_chat_admin_required(times=1)

        runner.run(
            ["chat", "users", "-c", "testchannel", "-o", str(users_path)],
            env=env,
            timeout=15.0,
            check=True,
        )

        assert any("CHAT_ADMIN_REQUIRED" in item for item in cluster.faults.triggered_history)
        data = json.loads(users_path.read_text(encoding="utf-8"))
        assert data["id"] in (2001, -1002001)
        all_ids = {
            u["id"]
            for bucket in ("users", "admins", "kicked", "banned", "bots")
            if isinstance(data.get(bucket), list)
            for u in data[bucket]
        }
        assert {1001, 1002}.issubset(all_ids)


def test_f22_t2_chat_export_invalid_type_and_input_counts_rejected(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Invalid `chat export -T` or wrong `-i` argument counts exit non-zero cleanly."""
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)

        bad_invocations = (
            ["chat", "export", "-c", "testchannel", "-T", "last", "-i", "1,2", "-o", "b1.json"],
            ["chat", "export", "-c", "testchannel", "-T", "id", "-i", "1,2,3", "-o", "b2.json"],
            ["chat", "export", "-c", "testchannel", "-T", "bogus", "-o", "b3.json"],
        )
        for args in bad_invocations:
            res = runner.run(args, env=env, cwd=sandbox.workdir)
            assert res.returncode != 0, f"Expected failure for invalid export args: {args!r}"
            assert "panicked at" not in res.stderr


def test_f22_t2_chat_users_missing_chat_nonexistent_peer_and_bad_ls_filter_rejected(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Missing `-c`, nonexistent peer in `chat users`, and invalid `chat ls -f` exit non-zero."""
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)

        res_no_chat = runner.run(
            ["chat", "users", "-o", str(sandbox.workdir / "u1.json")],
            env=env,
        )
        assert res_no_chat.returncode != 0

        res_bad_peer = runner.run(
            [
                "chat",
                "users",
                "-c",
                "nonexistent_peer_xyz",
                "-o",
                str(sandbox.workdir / "u2.json"),
            ],
            env=env,
        )
        assert res_bad_peer.returncode != 0

        res_bad_filter = runner.run(
            ["chat", "ls", "-f", "invalid(("],
            env=env,
        )
        assert res_bad_filter.returncode != 0


def test_f22_t2_filter_introspection_dash_and_false_export_filter(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`chat ls -f -` / `chat export -f -` introspect fields, and `-f false` exports empty list."""
    empty_out = sandbox.workdir / "empty_export.json"

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster,
            file_id=22150,
            dc_id=2,
            size=16_384,
            seed=260,
            msg_id=11,
            file_name="filtered_out.bin",
        )

        res_ls_fields = runner.run(["chat", "ls", "-f", "-"], env=env, check=True)
        for field in ("ID", "Type", "VisibleName", "Username", "Topics"):
            assert field in res_ls_fields.stdout

        res_exp_fields = runner.run(["chat", "export", "-f", "-"], env=env, check=True)
        for field in ("ID", "Date", "Message"):
            assert field in res_exp_fields.stdout

        runner.run(
            ["chat", "export", "-c", "testchannel", "-f", "false", "--all", "-o", str(empty_out)],
            env=env,
            check=True,
        )
        data = json.loads(empty_out.read_text(encoding="utf-8"))
        assert data["id"] in (2001, -1002001)
        assert data["messages"] == []
