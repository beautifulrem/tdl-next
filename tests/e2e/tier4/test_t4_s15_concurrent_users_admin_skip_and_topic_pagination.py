"""Tier 4 Scenario 15: Concurrent chat users (CHAT_ADMIN_REQUIRED partial skip) & forum topic short-batch pagination."""

from __future__ import annotations

import json
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import MockForumTopic, MockUser, MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster, seed_file
from helpers_pty import seed_m4_channels

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier4


def test_t4_s15_concurrent_chat_users_admin_skip_and_forum_topic_short_batch_pagination(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """E2E S15: Concurrent chat users (CHAT_ADMIN_REQUIRED skip) + short-batch forum --topic & --reply export."""
    users_path = sandbox.workdir / "s15_users.json"
    topic_path = sandbox.workdir / "s15_topic_export.json"
    reply_path = sandbox.workdir / "s15_reply_export.json"

    with MultiDcMockCluster() as cluster:
        seed_m4_channels(cluster)
        ch1 = cluster.state.channels[2001]
        alice = MockUser(
            id=1002,
            access_hash=222233330001,
            first_name="Alice",
            last_name="Admin",
            username="alice_admin",
            phone="15550001002",
            is_self=False,
        )
        bob = MockUser(
            id=1003,
            access_hash=222233330002,
            first_name="Bob",
            last_name="Member",
            username="bob_member",
            phone="15550001003",
            is_self=False,
        )
        carol_bot = MockUser(
            id=1004,
            access_hash=222233330003,
            first_name="Carol",
            last_name="Bot",
            username="carol_bot",
            phone="",
            is_self=False,
            is_bot=True,
        )
        ch1.participants.extend([alice, bob, carol_bot])
        ch1.admins = [cluster.state.self_user, alice]
        ch1.bots = [carol_bot]

        ch3 = cluster.state.channels[2003]
        ch3.topics = [
            MockForumTopic(id=10, title="General Forum Topic", top_message=25),
            MockForumTopic(id=50, title="Other Forum Topic", top_message=60),
        ]

        # Seed 15 short-batch (<100) reply messages inside topic 10 on forumchannel (2003).
        expected_topic_ids = set(range(11, 26))
        for mid in range(11, 26):
            seed_file(
                cluster,
                file_id=41500 + mid,
                dc_id=2,
                size=8_192,
                seed=1500 + mid,
                chat_id=2003,
                msg_id=mid,
                file_name=f"topic10_{mid}.bin",
                date=1700000000 + mid * 10,
                text=f"topic 10 msg {mid}",
                reply_to_msg_id=10,
            )
        # Seed a message in topic 50 to ensure topic 10 filtering isolates strictly.
        seed_file(
            cluster,
            file_id=41599,
            dc_id=2,
            size=8_192,
            seed=1599,
            chat_id=2003,
            msg_id=60,
            file_name="topic50_60.bin",
            date=1700000900,
            text="topic 50 msg 60",
            reply_to_msg_id=50,
        )

        env = bootstrap_authenticated_cluster(runner, cluster)
        cluster.faults.inject_chat_admin_required(times=1)

        proc_users = runner.spawn(
            ["chat", "users", "-c", "testchannel", "-o", str(users_path)],
            env=env,
        )
        proc_topic = runner.spawn(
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
                "1,100",
                "--all",
                "-o",
                str(topic_path),
            ],
            env=env,
        )

        out_u, err_u = proc_users.communicate(timeout=20.0)
        out_t, err_t = proc_topic.communicate(timeout=20.0)
        assert proc_users.returncode == 0, (
            f"chat users failed ({proc_users.returncode}):\n"
            f"{out_u.decode('utf-8', errors='replace')}\n{err_u.decode('utf-8', errors='replace')}"
        )
        assert proc_topic.returncode == 0, (
            f"chat export --topic failed ({proc_topic.returncode}):\n"
            f"{out_t.decode('utf-8', errors='replace')}\n{err_t.decode('utf-8', errors='replace')}"
        )

        assert any(
            "CHAT_ADMIN_REQUIRED" in item for item in cluster.faults.triggered_history
        )
        users_data = json.loads(users_path.read_text(encoding="utf-8"))
        assert users_data["id"] in (2001, -1002001)
        all_user_ids = {
            u["id"]
            for bucket in ("users", "admins", "kicked", "banned", "bots")
            if isinstance(users_data.get(bucket), list)
            for u in users_data[bucket]
        }
        assert {1001, 1002}.issubset(all_user_ids)

        topic_data = json.loads(topic_path.read_text(encoding="utf-8"))
        assert {m["id"] for m in topic_data["messages"]} == expected_topic_ids
        assert 60 not in {m["id"] for m in topic_data["messages"]}

        # Also verify --reply 10 short-batch pagination exports the exact 15 reply messages.
        runner.run(
            [
                "chat",
                "export",
                "-c",
                "forumchannel",
                "--reply",
                "10",
                "-T",
                "id",
                "-i",
                "1,100",
                "--all",
                "-o",
                str(reply_path),
            ],
            env=env,
            timeout=20.0,
            check=True,
        )
        reply_data = json.loads(reply_path.read_text(encoding="utf-8"))
        assert {m["id"] for m in reply_data["messages"]} == expected_topic_ids
