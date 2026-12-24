from __future__ import annotations

import json
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import (
    FaultRule,
    MockChannel,
    MockForumTopic,
    MockMessage,
    MockUser,
    MultiDcMockCluster,
)
from helpers_cluster import (
    authenticated_cluster,
    bootstrap_authenticated_cluster,
    seed_file,
)

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def test_allowed_chats_limit_what_is_listed_read_and_sent_to(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`TDLN_ALLOWED_CHATS` hides the other chats and refuses them as source or target."""
    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2002] = MockChannel(
            id=2002,
            access_hash=333344445555,
            title="Other Group",
            username="othergroup",
            megagroup=True,
            broadcast=False,
        )
        cluster.state.channels[2001].linked_chat_id = 2002
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(cluster, file_id=2801, msg_id=11)
        seed_file(cluster, file_id=2802, msg_id=12, chat_id=2002)
        source = sandbox.workdir / "note.bin"
        source.write_bytes(b"x" * 2048)
        me = f"user:{cluster.state.self_user.id}"
        only = {**env, "TDLN_ALLOWED_CHATS": "-1000000002001"}

        listed = runner.run(["chat", "ls", "--json"], env=only, check=True).json()
        assert [chat["id"] for chat in listed] == [2001]

        for command in (
            ["chat", "export", "-c", "othergroup", "-o", "other.json"],
            ["chat", "users", "-c", "-1000000002002", "-o", "users.json"],
            ["dl", "-u", "https://t.me/c/2002/12", "-d", "out"],
            ["dl", "-u", "https://t.me/othergroup/12", "-d", "out", "--dry-run"],
            ["dl", "--chat", "othergroup", "-d", "out"],
            # A comment link reads a message of the discussion group, whatever its post.
            ["dl", "-u", "https://t.me/c/2001/11?comment=12", "-d", "out"],
            ["up", "-p", str(source), "-c", "me"],
            ["up", "-p", str(source), "-c", "othergroup", "--dry-run"],
            ["fwd", "--from", "https://t.me/c/2001/11", "--to", "othergroup"],
            ["fwd", "--from", "https://t.me/c/2002/12", "--to", "testchannel"],
        ):
            res = runner.run([*command, "--json-errors"], env=only)
            error = json.loads(res.stderr.splitlines()[-1])
            assert (res.returncode, error["code"]) == (5, "policy"), (command, error)
            assert "TDLN_ALLOWED_CHATS" in error["message"]
        assert not cluster.state.sent_media
        assert not cluster.state.forwarded_messages
        assert not (sandbox.workdir / "other.json").exists()

        export = ["chat", "export", "-c", "testchannel", "-o", "allowed.json"]
        runner.run(export, env=only, check=True)
        download = ["dl", "-u", "https://t.me/c/2001/11", "-d", "out"]
        runner.run(download, env=only, check=True)
        both = {**env, "TDLN_ALLOWED_CHATS": f"-1000000002001, {me}"}
        forward = ["fwd", "--from", "https://t.me/c/2001/11", "--to", "me"]
        runner.run(forward, env=both, check=True)
        assert cluster.state.forwarded_messages or cluster.state.sent_media

        for unusable in ("@name", ""):
            res = runner.run(
                ["chat", "ls"], env={**env, "TDLN_ALLOWED_CHATS": unusable}
            )
            assert res.returncode == 2, res.stderr


@pytest.mark.parametrize("replace", [False, True])
def test_channel_fixture_resets_members_and_topics(
    runner: TdlRunner, sandbox: Sandbox, replace: bool
) -> None:
    with MultiDcMockCluster() as cluster:
        bot = MockUser(id=2009, username="fixturebot", is_self=False, is_bot=True)
        member = cluster.state.self_user

        def forum() -> MockChannel:
            return MockChannel(
                id=2003,
                access_hash=444455556666,
                title="Forum",
                username="forumchan",
                megagroup=True,
                broadcast=False,
                forum=True,
            )

        ch = forum()
        ch.participants = [member, bot]
        ch.admins = ch.kicked = ch.banned = [member]
        ch.bots = []
        ch.topics = [MockForumTopic(id=1, title="General")]
        cluster.state.channels[2003] = ch
        env = bootstrap_authenticated_cluster(runner, cluster)

        def members(name: str) -> dict[str, list[int]]:
            path = sandbox.workdir / name
            runner.run(
                ["chat", "users", "-c", "forumchan", "-o", str(path)],
                env=env,
                check=True,
            )
            data = json.loads(path.read_text())
            return {
                key: sorted(u["id"] for u in data[key])
                for key in ("users", "admins", "kicked", "banned", "bots")
            }

        def topics() -> list[int]:
            rows = runner.run(["chat", "ls", "--json"], env=env, check=True).json()
            row = next(r for r in rows if r["id"] == 2003)
            assert "topics_error" not in row
            return [t["id"] for t in row.get("topics", [])]

        # A partial update must leave the other buckets alone.
        cluster.state._http.post(
            "/v1/seed/participants", {"channel_id": 2003, "admins": [member.id]}
        )
        assert members("before.json") == {
            "users": [member.id, bot.id],
            "admins": [member.id],
            "kicked": [member.id],
            "banned": [member.id],
            "bots": [],
        }
        assert topics() == [1]

        if replace:
            cluster.state.channels[2003] = forum()
            assert topics() == []
            assert not any(members("empty.json").values())
            ch.participants.append(member)
            ch.topics.append(MockForumTopic(id=2, title="Obsolete"))
            assert topics() == []
            assert not any(members("detached.json").values())
        else:
            ch.admins = ch.kicked = ch.banned = ch.bots = None
            assert members("reset.json") == {
                "users": [member.id, bot.id],
                "admins": [],
                "kicked": [],
                "banned": [],
                "bots": [bot.id],
            }
            assert topics() == [1]


@pytest.mark.parametrize("remove", ["clear", "delete", "replace", "keep"])
def test_private_history_and_same_numbered_channel_stay_separate(
    runner: TdlRunner, sandbox: Sandbox, remove: str
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        cluster.state.channels[2001].participants.append(
            MockUser(id=2001, username="samepeer", is_self=False)
        )
        cluster.state.messages[2001] = [
            MockMessage(id=42, peer_user_id=2001, text="private")
        ]

        def exported(target: str, name: str) -> list[int]:
            path = sandbox.workdir / name
            runner.run(
                [
                    "chat",
                    "export",
                    "-c",
                    target,
                    "-T",
                    "last",
                    "-i",
                    "10",
                    "--all",
                    "-o",
                    str(path),
                ],
                env=env,
                check=True,
            )
            return [m["id"] for m in json.loads(path.read_text())["messages"]]

        assert exported("user:2001", "before.json") == [42]
        if remove == "clear":
            cluster.state.messages[2001].clear()
        elif remove == "delete":
            del cluster.state.messages[2001]
        elif remove == "replace":
            cluster.state.messages[2001] = []
        remaining = [42] if remove == "keep" else []
        assert exported("testchannel", "channel.json") == [10]
        assert exported("user:2001", "user.json") == remaining

        seed_file(cluster, file_id=123, chat_id=2001, msg_id=11)
        assert sorted(exported("testchannel", "seeded.json")) == [10, 11]
        assert all(m.peer_channel_id == 2001 for m in cluster.state.messages[2001])
        cluster.state.messages[2001].clear()
        assert exported("testchannel", "empty.json") == []
        assert exported("user:2001", "private.json") == remaining


@pytest.mark.parametrize("fmt", ["table", "json", "jsonl"])
def test_f22_t2_chat_list_reports_unavailable_forum_topics(
    runner: TdlRunner, fmt: str
) -> None:
    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2003] = MockChannel(
            id=2003,
            access_hash=444455556666,
            title="Forum",
            username="forumchan",
            megagroup=True,
            broadcast=False,
            forum=True,
            topics=[MockForumTopic(id=1, title="General")],
        )
        env = bootstrap_authenticated_cluster(runner, cluster)
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="messages.getForumTopics",
                action="rpc_error",
                error_code=403,
                error_message="CHAT_ADMIN_REQUIRED",
                remaining=1,
            )
        )
        result = runner.run(["chat", "ls", "-o", fmt], env=env, check=True)
        assert "unable to list forum topics" in result.stderr
        assert "2003" in result.stderr
        if fmt == "table":
            assert "Forum" in result.stdout and "General" not in result.stdout
        else:
            rows = result.json() if fmt == "json" else result.jsonl()
            by_id = {row["id"]: row for row in rows}
            assert by_id[2003]["topics_error"]
            assert not by_id[2003].get("topics")
            assert "topics_error" not in by_id[2001]
        recovered = runner.run(["chat", "ls", "--json"], env=env, check=True)
        forum = next(row for row in recovered.json() if row["id"] == 2003)
        assert forum["topics"][0]["title"] == "General"
        assert "topics_error" not in forum
        assert "unable to list forum topics" not in recovered.stderr


def test_f22_t2_chat_export_short_batch_pagination_completes_without_drop_or_hang(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`chat export` handles short batches (<100 messages) cleanly without early stop or stall."""
    out_path = sandbox.workdir / "short_batch.json"

    with authenticated_cluster(runner) as (cluster, env):
        for mid in range(11, 16):
            seed_file(
                cluster,
                file_id=22100 + mid,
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


@pytest.mark.parametrize(
    "filters", [("admins", "kicked", "banned"), (0xB4608969, "kicked")]
)
def test_f22_t2_chat_users_partial_skip_on_chat_admin_required(
    runner: TdlRunner, sandbox: Sandbox, filters: tuple[int | str, ...]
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
        cluster.faults.inject_chat_admin_required(times=1, filters=filters)

        runner.run(
            ["chat", "users", "-c", "testchannel", "-o", str(users_path)],
            env=env,
            timeout=15.0,
            check=True,
        )

        assert any(
            "CHAT_ADMIN_REQUIRED" in item for item in cluster.faults.triggered_history
        )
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
    with authenticated_cluster(runner) as (_cluster, env):
        bad_invocations = (
            [
                "chat",
                "export",
                "-c",
                "testchannel",
                "-T",
                "last",
                "-i",
                "1,2",
                "-o",
                "b1.json",
            ],
            [
                "chat",
                "export",
                "-c",
                "testchannel",
                "-T",
                "id",
                "-i",
                "1,2,3",
                "-o",
                "b2.json",
            ],
            ["chat", "export", "-c", "testchannel", "-T", "bogus", "-o", "b3.json"],
        )
        for args in bad_invocations:
            res = runner.run(args, env=env, cwd=sandbox.workdir)
            assert res.returncode != 0, (
                f"Expected failure for invalid export args: {args!r}"
            )
            assert "panicked at" not in res.stderr


def test_f22_t2_chat_users_missing_chat_and_nonexistent_peer_rejected(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Missing `-c` and nonexistent peer in `chat users` exit non-zero."""
    with authenticated_cluster(runner) as (_cluster, env):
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
