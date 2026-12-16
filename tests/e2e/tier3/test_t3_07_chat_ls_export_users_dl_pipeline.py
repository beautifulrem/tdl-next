"""Tier 3 Pair 7: `chat ls` + `chat export` (short-batch + `--topic`/`--reply`) + `chat users` (`CHAT_ADMIN_REQUIRED`) + `dl -f`."""

from __future__ import annotations

import json
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import (
    MockChannel,
    MockForumTopic,
    MockUser,
    MultiDcMockCluster,
)
from helpers_cluster import (
    assert_file_hashes,
    bootstrap_authenticated_cluster,
    seed_file,
)
from helpers_media import non_part_files
from helpers_pty import seed_m4_channels

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier3


def test_t3_chat_ls_to_short_batch_topic_export_to_dl_f(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """`chat ls -o json` -> `chat export --topic --all --with-content` (short batch) -> `dl -f`."""
    topic_json = sandbox.workdir / "topic_export.json"
    out_dir = sandbox.workdir / "topic_dl"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        seed_m4_channels(cluster)
        cluster.state.channels[2003].topics.append(
            MockForumTopic(id=10, title="Release Artifacts", top_message=13)
        )
        expected_shas: list[str] = []
        for idx, mid in enumerate((11, 12, 13)):
            _, sha = seed_file(
                cluster,
                file_id=30701 + idx,
                size=16_384,
                seed=350 + idx,
                chat_id=2003,
                msg_id=mid,
                file_name=f"topic_item_{mid}.bin",
                date=1700000100 + idx * 10,
                text=f"topic artifact {mid}",
                reply_to_msg_id=10,
            )
            expected_shas.append(sha)

        seed_file(
            cluster,
            file_id=30710,
            size=16_384,
            seed=359,
            chat_id=2003,
            msg_id=14,
            file_name="other_topic_14.bin",
            date=1700000200,
            reply_to_msg_id=99,
        )
        env = bootstrap_authenticated_cluster(runner, cluster)

        ls_res = runner.run(
            ["chat", "ls", "-o", "json"],
            env=env,
            check=True,
        )
        group_ids = {d["id"] for d in ls_res.json() if d.get("type") == "group"}
        assert {2002, 2003}.issubset(group_ids)
        assert 2001 not in group_ids

        cluster.clear_audit()
        runner.run(
            [
                "chat",
                "export",
                "-c",
                "forumchannel",
                "--topic",
                "10",
                "-T",
                "id",
                "-i",
                "11,15",
                "--all",
                "--with-content",
                "-o",
                str(topic_json),
            ],
            env=env,
            timeout=15.0,
            check=True,
        )
        assert "messages.getReplies" in cluster.state.rpc_names
        exported = json.loads(topic_json.read_text(encoding="utf-8"))
        assert {m["id"] for m in exported["messages"]} == {11, 12, 13}

        runner.run(
            ["dl", "-f", str(topic_json), "-d", str(out_dir)],
            env=env,
            check=True,
        )
        files = non_part_files(out_dir)
        assert len(files) == 3
        assert_file_hashes(files, expected_shas)


def test_t3_chat_users_admin_required_partial_skip_and_reply_export(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """`chat users` handles CHAT_ADMIN_REQUIRED partial skip alongside `chat export --reply`."""
    users_path = sandbox.workdir / "users.json"
    replies_path = sandbox.workdir / "replies.json"

    with MultiDcMockCluster() as cluster:
        ch = cluster.state.channels[2001]
        alice = MockUser(
            id=1002,
            access_hash=222233330001,
            first_name="Alice",
            last_name="User",
            username="alice",
            phone="15550001002",
            is_self=False,
        )
        bob = MockUser(
            id=1003,
            access_hash=222233330002,
            first_name="Bob",
            last_name="Admin",
            username="bob",
            phone="15550001003",
            is_self=False,
        )
        ch.participants.extend([alice, bob])
        ch.admins = [bob]
        ch.linked_chat_id = 2002
        cluster.state.channels[2002] = MockChannel(
            id=2002,
            access_hash=333344445555,
            title="Linked Discussion",
            username="linkeddisc",
            megagroup=True,
            broadcast=False,
            participants=[cluster.state.self_user],
        )

        reply_hashes = []
        for offset, mid in enumerate([11, 12]):
            _, digest = seed_file(
                cluster,
                file_id=30720 + offset,
                size=8192,
                seed=360 + offset,
                chat_id=2002,
                msg_id=mid,
                file_name=f"rep{mid}.bin",
                date=1700000000 + 10 * mid,
                reply_to_msg_id=10,
            )
            reply_hashes.append(digest)
        seed_file(
            cluster,
            file_id=30722,
            size=8192,
            seed=362,
            chat_id=2001,
            msg_id=13,
            file_name="nonrep13.bin",
            date=1700000130,
        )

        env = bootstrap_authenticated_cluster(runner, cluster)
        cluster.faults.inject_chat_admin_required(times=1)

        result = runner.run(
            ["chat", "users", "-c", "testchannel", "-o", str(users_path)],
            env=env,
            timeout=15.0,
            check=True,
        )
        assert any("CHAT_ADMIN_REQUIRED" in h for h in cluster.faults.triggered_history)
        users_data = json.loads(users_path.read_text(encoding="utf-8"))
        assert "skipped buckets: admins" in result.stdout
        assert sorted(u["id"] for u in users_data["users"]) == [1001, 1002, 1003]
        for bucket in ("admins", "kicked", "banned", "bots"):
            assert users_data[bucket] == []

        runner.run(
            [
                "chat",
                "export",
                "-c",
                "testchannel",
                "--reply",
                "10",
                "-T",
                "last",
                "-i",
                "5",
                "-o",
                str(replies_path),
            ],
            env=env,
            timeout=15.0,
            check=True,
        )
        replies_data = json.loads(replies_path.read_text(encoding="utf-8"))
        assert replies_data["id"] == 2002
        assert {m["id"] for m in replies_data["messages"]} == {11, 12}
        out = sandbox.workdir / "linked"
        runner.run(["dl", "-f", str(replies_path), "-d", str(out)], env=env, check=True)
        files = non_part_files(out)
        assert len(files) == 2
        assert_file_hashes(files, reply_hashes)
