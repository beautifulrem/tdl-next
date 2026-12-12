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
from helpers_cluster import bootstrap_authenticated_cluster, seed_file

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1


def test_f22_t1_chat_ls_table_json_and_jsonl(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`chat ls` supports table, json, and jsonl output formats with dialog metadata."""
    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2002] = MockChannel(
            id=2002,
            access_hash=333344445555,
            title="Mock Group",
            username="mockgroup",
            megagroup=True,
            broadcast=False,
        )
        env = bootstrap_authenticated_cluster(runner, cluster)

        res_table = runner.run(["chat", "ls", "-o", "table"], env=env, check=True)
        assert "2001" in res_table.stdout
        assert "Test Channel" in res_table.stdout
        assert "-1000000002001" in res_table.stdout

        res_json = runner.run(["chat", "ls", "-o", "json"], env=env, check=True)
        dialogs_json = res_json.json()
        assert isinstance(dialogs_json, list)
        by_id = {d["id"]: d for d in dialogs_json}
        assert {2001, 2002}.issubset(by_id.keys())
        assert by_id[2001]["type"] == "channel"
        assert by_id[2001]["target"] == "-1000000002001"
        assert by_id[2001]["username"] == "testchannel"
        assert by_id[2002]["type"] == "group"

        res_jsonl = runner.run(["chat", "ls", "-o", "jsonl"], env=env, check=True)
        dialogs_jsonl = res_jsonl.jsonl()
        assert {d["id"] for d in dialogs_jsonl} >= {2001, 2002}
        assert any(d["target"] == "-1000000002002" for d in dialogs_jsonl)


def test_f22_t1_chat_ls_json_channel_group_and_forum_fields(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`chat ls -o json` returns accurate channel, group, and forum topic fields."""
    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2002] = MockChannel(
            id=2002,
            access_hash=333344445555,
            title="Mock Supergroup",
            username="mockgroup",
            megagroup=True,
            broadcast=False,
        )
        cluster.state.channels[2003] = MockChannel(
            id=2003,
            access_hash=444455556666,
            title="Forum Channel",
            username="forumchan",
            megagroup=True,
            broadcast=False,
            forum=True,
            topics=[MockForumTopic(id=1, title="General")],
        )
        env = bootstrap_authenticated_cluster(runner, cluster)

        res = runner.run(
            ["chat", "ls", "-o", "json"],
            env=env,
            check=True,
        )
        rows = res.json()
        assert isinstance(rows, list)
        by_id = {d["id"]: d for d in rows}
        assert {2001, 2002, 2003}.issubset(by_id.keys())
        assert by_id[2001]["type"] == "channel"
        assert by_id[2001]["username"] == "testchannel"
        assert by_id[2002]["type"] == "group"
        assert by_id[2002]["visible_name"] == "Mock Supergroup"
        assert by_id[2003]["type"] == "group"
        assert by_id[2003]["username"] == "forumchan"
        assert by_id[2003].get("topics")
        assert any(
            t.get("id") == 1 and t.get("title") == "General"
            for t in by_id[2003]["topics"]
        )


def test_export_reflects_mock_message_removals(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2002] = MockChannel(
            id=2002, access_hash=333344445555, title="Second", username="second"
        )
        env = bootstrap_authenticated_cluster(runner, cluster)
        for chat_id, msg_id in [(2001, 11), (2001, 12), (2002, 11)]:
            seed_file(
                cluster, file_id=chat_id * 100 + msg_id, chat_id=chat_id, msg_id=msg_id
            )

        def exported(chat: str) -> set[int]:
            out = sandbox.workdir / f"{chat}.json"
            out.unlink(missing_ok=True)
            runner.run(
                [
                    "chat",
                    "export",
                    "-c",
                    chat,
                    "-T",
                    "last",
                    "-i",
                    "20",
                    "-o",
                    str(out),
                ],
                env=env,
                check=True,
            )
            return {msg["id"] for msg in json.loads(out.read_text())["messages"]}

        messages = cluster.state.messages[2001]
        assert {11, 12} <= exported("testchannel")
        removed = messages.pop()
        assert 12 not in exported("testchannel")
        removed.text = "detached"
        assert 12 not in exported("testchannel")
        cluster.state.messages[2001] = [removed]
        assert exported("testchannel") == {12}
        cluster.state.messages[2001].clear()
        assert exported("testchannel") == set()
        assert exported("second") == {11}


def test_f22_t1_chat_export_types_id_time_and_last(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`chat export` supports -T id, -T time, and -T last modes."""
    out_id = sandbox.workdir / "export_id.json"
    out_time = sandbox.workdir / "export_time.json"
    out_last = sandbox.workdir / "export_last.json"

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster,
            file_id=22001,
            dc_id=2,
            size=16_384,
            seed=240,
            msg_id=11,
            file_name="f11.bin",
            date=1700000100,
        )
        seed_file(
            cluster,
            file_id=22002,
            dc_id=2,
            size=16_384,
            seed=241,
            msg_id=12,
            file_name="f12.bin",
            date=1700000200,
        )
        seed_file(
            cluster,
            file_id=22003,
            dc_id=2,
            size=16_384,
            seed=242,
            msg_id=13,
            file_name="f13.bin",
            date=1700000300,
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
                "11,12",
                "-o",
                str(out_id),
            ],
            env=env,
            check=True,
        )
        data_id = json.loads(out_id.read_text(encoding="utf-8"))
        assert {m["id"] for m in data_id["messages"]} == {11, 12}

        runner.run(
            [
                "chat",
                "export",
                "-c",
                "testchannel",
                "-T",
                "time",
                "-i",
                "1700000150,1700000250",
                "-o",
                str(out_time),
            ],
            env=env,
            check=True,
        )
        data_time = json.loads(out_time.read_text(encoding="utf-8"))
        assert {m["id"] for m in data_time["messages"]} == {12}

        runner.run(
            [
                "chat",
                "export",
                "-c",
                "testchannel",
                "-T",
                "last",
                "-i",
                "2",
                "-o",
                str(out_last),
            ],
            env=env,
            check=True,
        )
        data_last = json.loads(out_last.read_text(encoding="utf-8"))
        assert len(data_last["messages"]) == 2


def test_f22_t1_chat_export_with_content_raw_all_and_topic(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`chat export --with-content --raw --all` includes text-only msgs, raw payload, and --topic.

    Note: `--topic` targets a non-broadcast forum megagroup (`forumgroup`, id=2002) to avoid the
    `broadcast=True` `channels.getFullChannel` RPC path. Full runtime execution of pagination
    (`--all`), `--topic` (`messages.getReplies`), and per-channel `channels.getParticipants`
    against `MultiDcMockCluster` depends on `tdl-mock-dc` honoring
    `peer`/`offset_id`/`max_id`/`min_id`/`limit`/`msg_id` and encoding `reply_to_msg_id`.
    """
    out_full = sandbox.workdir / "export_full.json"
    out_topic = sandbox.workdir / "export_topic.json"

    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2002] = MockChannel(
            id=2002,
            access_hash=333344445555,
            title="Forum Group",
            username="forumgroup",
            broadcast=False,
            megagroup=True,
            forum=True,
        )
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster,
            file_id=22004,
            dc_id=2,
            size=16_384,
            seed=243,
            msg_id=11,
            file_name="topic_item.bin",
            date=1700000100,
            text="caption eleven",
            reply_to_msg_id=10,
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
                "10,15",
                "--with-content",
                "--raw",
                "--all",
                "-o",
                str(out_full),
            ],
            env=env,
            check=True,
        )
        full_data = json.loads(out_full.read_text(encoding="utf-8"))
        assert full_data["id"] in (2001, -1002001)
        by_id = {m["id"]: m for m in full_data["messages"]}
        # Message 10 is text-only (requires --all), Message 11 is media.
        assert {10, 11}.issubset(by_id.keys())
        assert "Hello from mock channel" in by_id[10]["text"]
        assert by_id[11]["text"] == "caption eleven"
        assert isinstance(by_id[11]["date"], int)
        assert isinstance(by_id[11]["raw"], dict)

        # Seed a reply message inside the non-broadcast forum megagroup (id=2002) for topic 10.
        seed_file(
            cluster,
            file_id=22005,
            dc_id=2,
            size=16_384,
            seed=244,
            chat_id=2002,
            msg_id=12,
            file_name="forum_topic_item.bin",
            date=1700000150,
            text="forum reply item",
            reply_to_msg_id=10,
        )

        # Mock DC must honor peer/offset_id/limit/msg_id and
        # serialize reply_to_msg_id for --all / --topic pagination to advance.
        cluster.state.audit_log.clear()
        runner.run(
            [
                "chat",
                "export",
                "-c",
                "forumgroup",
                "--topic",
                "10",
                "-T",
                "id",
                "-i",
                "10,15",
                "--all",
                "-o",
                str(out_topic),
            ],
            env=env,
            check=True,
        )
        topic_data = json.loads(out_topic.read_text(encoding="utf-8"))
        assert topic_data["messages"]
        assert any(e.rpc_name == "messages.getReplies" for e in cluster.state.audit_log)


def test_f22_t1_chat_users_exports_participants_json(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`chat users -c <chat> -o users.json` exports channel participant records."""
    users_path = sandbox.workdir / "users.json"

    with MultiDcMockCluster() as cluster:
        ch = cluster.state.channels[2001]
        ch.participants.extend(
            [
                MockUser(
                    id=1002,
                    access_hash=222233330001,
                    first_name="Alice",
                    last_name="Tester",
                    username="alice",
                    phone="15550001002",
                    is_self=False,
                ),
                MockUser(
                    id=1003,
                    access_hash=222233330002,
                    first_name="Bob",
                    last_name="Tester",
                    username="bob",
                    phone="15550001003",
                    is_self=False,
                ),
            ]
        )
        env = bootstrap_authenticated_cluster(runner, cluster)

        runner.run(
            ["chat", "users", "-c", "testchannel", "-o", str(users_path)],
            env=env,
            check=True,
        )

        data = json.loads(users_path.read_text(encoding="utf-8"))
        assert data["id"] in (2001, -1002001)
        all_users: list[dict[str, object]] = []
        for bucket in ("users", "admins", "bots"):
            entries = data.get(bucket)
            if isinstance(entries, list):
                all_users.extend(entries)
        exported_ids = {u["id"] for u in all_users}
        exported_usernames = {u.get("username") for u in all_users}
        assert {1001, 1002, 1003}.issubset(exported_ids)
        assert {"mockuser", "alice", "bob"}.issubset(exported_usernames)
