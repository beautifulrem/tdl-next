from __future__ import annotations

import os
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import write_chat_export_json
from harness.mock_dc_client import (
    FaultRule,
    MockChannel,
    MockMessage,
    MultiDcMockCluster,
)
from helpers_cluster import (
    bootstrap_authenticated_cluster,
    reassemble_uploaded_parts,
    seed_file,
    sha256_bytes,
)

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1


@pytest.mark.parametrize("operation", ["dl", "fwd"])
def test_album_expansion_counts_messages_across_id_gaps(
    runner: TdlRunner, sandbox: Sandbox, operation: str
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        expected = [11, 42, 43]
        for mid in expected:
            seed_file(
                cluster,
                msg_id=mid,
                file_id=21000 + mid,
                grouped_id=77,
                file_name=f"{mid}.bin",
                size=4096,
                seed=mid,
            )
        # Place the album outside the newest history page.
        cluster.state.messages[2001].extend(MockMessage(id=i) for i in range(80, 130))
        directory = sandbox.workdir / "album"
        for anchors in [(11,), (43,), (11, 43)]:
            args = [operation, "--json"]
            for mid in anchors:
                args.extend(
                    [
                        "-u" if operation == "dl" else "--from",
                        f"https://t.me/c/2001/{mid}",
                    ]
                )
            if operation == "dl":
                args.extend(
                    ["--group", "--template", "{{ .FileName }}", "-d", str(directory)]
                )
            items = runner.run([*args, "--dry-run"], env=env, check=True).json()[
                "dry_run_items"
            ]
            if operation == "dl":
                assert [item["message_id"] for item in items] == expected
            else:
                assert [item["message_ids"] for item in items] == [expected]
        runner.run(args, env=env, check=True)
        if operation == "dl":
            assert sorted(p.name for p in directory.glob("*.bin")) == [
                "11.bin",
                "42.bin",
                "43.bin",
            ]
        else:
            assert [m["source_msg_ids"] for m in cluster.state.forwarded_messages] == [
                expected
            ]


@pytest.mark.parametrize("operation", ["dl", "fwd"])
def test_desc_orders_across_chats_in_preview_and_execution(
    runner: TdlRunner, sandbox: Sandbox, operation: str
) -> None:
    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2002] = MockChannel(
            id=2002, access_hash=333344445555, title="Second", username="secondchan"
        )
        env = bootstrap_authenticated_cluster(runner, cluster)
        args = [operation, "--desc", "--json", "--limit", "1"]
        for chat, msg, group in [
            (2001, 11, None),
            (2001, 79, None),
            (2002, 78, 91),
            (2002, 80, 91),
            (2002, 50, None),
        ]:
            seed_file(
                cluster,
                chat_id=chat,
                msg_id=msg,
                grouped_id=group,
                file_id=21100 + msg,
                size=4096,
                file_name=f"{msg}.bin",
            )
            if msg != 80:
                args.extend(
                    [
                        "-u" if operation == "dl" else "--from",
                        f"https://t.me/c/{chat}/{msg}",
                    ]
                )
        if operation == "dl":
            args.extend(
                [
                    "--group",
                    "--template",
                    "{{ .FileName }}",
                    "-d",
                    str(sandbox.workdir / "desc"),
                ]
            )
        plan = runner.run([*args, "--dry-run"], env=env, check=True).json()[
            "dry_run_items"
        ]
        actual = runner.run(args, env=env, check=True).json()
        if operation == "dl":
            expected = [80, 79, 78, 50, 11]
            assert [item["message_id"] for item in plan] == expected
            assert [Path(item["destination"]).name for item in actual["completed"]] == [
                f"{msg}.bin" for msg in expected
            ]
        else:
            # One forward request must keep the whole album together.
            expected_groups = [[80, 78], [79], [50], [11]]
            assert [item["message_ids"] for item in plan] == expected_groups
            assert [
                m["source_msg_ids"] for m in cluster.state.forwarded_messages
            ] == expected_groups


def test_f21_t1_forward_direct_from_url_and_export_json(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`forward --mode direct` forwards from both t.me URLs and exported JSON files."""
    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2002] = MockChannel(
            id=2002,
            access_hash=333344445555,
            title="Target Channel",
            username="targetchan",
        )
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster,
            file_id=21001,
            dc_id=2,
            size=65_536,
            seed=220,
            chat_id=2001,
            msg_id=11,
            file_name="fwd.bin",
        )

        # 1. Direct forward from URL.
        runner.run(
            [
                "forward",
                "--from",
                "https://t.me/c/2001/11",
                "--to",
                "targetchan",
                "--mode",
                "direct",
            ],
            env=env,
            check=True,
        )
        assert len(cluster.state.forwarded_messages) == 1
        assert not cluster.state.sent_media

        # 2. Direct forward from exported JSON file.
        cluster.state.forwarded_messages.clear()
        export_path = write_chat_export_json(
            sandbox.workdir / "fwd_export.json",
            chat_id=2001,
            messages=[{"id": 11, "type": "message", "file": "fwd.bin"}],
        )
        runner.run(
            [
                "forward",
                "--from",
                str(export_path),
                "--to",
                "targetchan",
                "--mode",
                "direct",
            ],
            env=env,
            check=True,
        )
        assert len(cluster.state.forwarded_messages) == 1
        assert not cluster.state.sent_media

        # 3. A `--from` path with trailing whitespace is a file name, not trimmed link syntax.
        if os.name == "posix":
            seed_file(
                cluster,
                file_id=21012,
                dc_id=2,
                size=8192,
                seed=223,
                chat_id=2001,
                msg_id=12,
                file_name="other.bin",
            )
            spaced = write_chat_export_json(
                sandbox.workdir / "fwd_export.json ",
                chat_id=2001,
                messages=[{"id": 12, "type": "message", "file": "other.bin"}],
            )
            preview = runner.run(
                [
                    "fwd",
                    "--from",
                    f"./{spaced.name}",
                    "--to",
                    "targetchan",
                    "--dry-run",
                    "--json",
                ],
                env=env,
                cwd=sandbox.workdir,
                check=True,
            ).json()
            assert [item["message_ids"] for item in preview["dry_run_items"]] == [[12]]
            assert len(cluster.state.forwarded_messages) == 1


def test_f21_t1_forward_mode_clone_with_edit_html(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`forward --mode clone --edit` downloads, re-uploads, and sends edited media without forwardMessages."""
    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2002] = MockChannel(
            id=2002,
            access_hash=333344445555,
            title="Target Channel",
            username="targetchan",
        )
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster,
            file_id=21002,
            dc_id=2,
            size=128 * 1024,
            seed=221,
            chat_id=2001,
            msg_id=11,
            file_name="clone.bin",
            text="original caption",
        )
        cluster.state.audit_log.clear()

        runner.run(
            [
                "forward",
                "--from",
                "https://t.me/c/2001/11",
                "--to",
                "targetchan",
                "--mode",
                "clone",
                "--edit",
                "<b>edited:</b> original caption",
            ],
            env=env,
            check=True,
        )

        rpcs = {e.rpc_name for e in cluster.state.audit_log}
        assert "messages.sendMedia" in rpcs
        assert len(cluster.state.sent_media) == 1
        assert cluster.state.sent_media[0]["peer_id"] == 2002
        assert cluster.state.sent_media[0]["caption"] == "edited: original caption"
        assert cluster.state.sent_media[0]["media_kind"] == "document"
        assert not cluster.state.forwarded_messages


def test_f21_t1_protected_chat_auto_fallback_to_clone(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Protected (noforwards) source channels automatically fall back from direct to clone mode."""
    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2002] = MockChannel(
            id=2002,
            access_hash=333344445555,
            title="Protected Source",
            username="protectedsrc",
            noforwards=True,
        )
        cluster.state.channels[2003] = MockChannel(
            id=2003,
            access_hash=444455556666,
            title="Dest Channel",
            username="destchan",
        )
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=21003,
            dc_id=2,
            size=65_536,
            seed=222,
            chat_id=2002,
            msg_id=21,
            file_name="secret_media.bin",
            noforwards=True,
        )
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="messages.forwardMessages",
                action="rpc_error",
                error_code=400,
                error_message="CHAT_FORWARDS_RESTRICTED",
                remaining=None,
            )
        )

        runner.run(
            [
                "forward",
                "--from",
                "https://t.me/c/2002/21",
                "--to",
                "destchan",
                "--mode",
                "direct",
            ],
            env=env,
            check=True,
        )

        assert not cluster.state.forwarded_messages
        assert len(cluster.state.sent_media) == 1
        fid = next(iter(cluster.state.uploaded_parts))
        assert sha256_bytes(reassemble_uploaded_parts(cluster, fid)) == expected_sha


@pytest.mark.parametrize("staged", [False, True])
@pytest.mark.parametrize(
    ("flags", "captions"),
    [
        ([], ["", "two", "three"]),
        (["--desc"], ["three", "two", ""]),
        (["--edit", "<b>updated</b>"], ["updated", "", ""]),
        (["--drop-captions"], ["", "", ""]),
    ],
)
def test_f21_clone_keeps_captions_with_the_original_items(
    runner: TdlRunner, staged: bool, flags: list[str], captions: list[str]
) -> None:
    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2001].noforwards = staged
        env = bootstrap_authenticated_cluster(runner, cluster)
        for mid, text in enumerate(["", "two", "three"], start=31):
            seed_file(
                cluster, msg_id=mid, file_id=9110 + mid, grouped_id=654, size=4096
            )
            cluster.state.messages[2001][-1].text = text
        runner.run(
            ["fwd", "--from", "https://t.me/c/2001/32", "--mode", "clone", *flags],
            env=env,
            check=True,
        )
        (album,) = cluster.state.sent_media
        assert album["captions"] == captions
        if "--edit" in flags:
            assert [len(e) for e in album["entities"]] == [1, 0, 0]


@pytest.mark.parametrize(
    ("links", "flags", "expected"),
    [
        (["22"], [], [[21, 22, 23]]),
        (["22"], ["--single"], [[22]]),
        (["21?single", "22"], [], [[21, 22, 23]]),
        (["21?single", "22"], ["--desc"], [[23, 22, 21]]),
        (["23?single", "22"], ["--desc"], [[23, 22, 21]]),
        (["21?single", "22"], ["--single"], [[21], [22]]),
        (["21?single", "22?single"], ["--desc"], [[22], [21]]),
    ],
)
def test_f21_t1_album_link_scope_in_preview_and_delivery(
    runner: TdlRunner, links: list[str], flags: list[str], expected: list[list[int]]
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        for msg_id in (21, 22, 23):
            seed_file(
                cluster,
                chat_id=2001,
                msg_id=msg_id,
                grouped_id=9200,
                file_id=9200 + msg_id,
                size=4096,
                file_name=f"{msg_id}.bin",
            )
        args = ["fwd", "--json", *flags]
        for link in links:
            args.extend(["--from", f"https://t.me/c/2001/{link}"])
        plan = runner.run([*args, "--dry-run"], env=env, check=True).json()
        assert [item["message_ids"] for item in plan["dry_run_items"]] == expected
        assert not cluster.state.forwarded_messages
        runner.run(args, env=env, check=True)
        sent = cluster.state.forwarded_messages
        assert [m["source_msg_ids"] for m in sent] == expected


def test_f21_t1_to_topic_silent_and_single(runner: TdlRunner, sandbox: Sandbox) -> None:
    """`--single` routes both explicitly selected messages to a topic separately."""
    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2002] = MockChannel(
            id=2002,
            access_hash=333344445555,
            title="Forum Target",
            username="targetchan",
            forum=True,
        )
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster,
            file_id=21004,
            dc_id=2,
            size=32_768,
            seed=223,
            chat_id=2001,
            msg_id=11,
            file_name="g1.bin",
            grouped_id=9101,
        )
        seed_file(
            cluster,
            file_id=21005,
            dc_id=2,
            size=32_768,
            seed=224,
            chat_id=2001,
            msg_id=12,
            file_name="g2.bin",
            grouped_id=9101,
        )

        runner.run(
            [
                "forward",
                "--from",
                "https://t.me/c/2001/11",
                "--from",
                "https://t.me/c/2001/12",
                "--to",
                "targetchan",
                "--topic",
                "42",
                "--silent",
                "--single",
            ],
            env=env,
            check=True,
        )

        fwds = cluster.state.forwarded_messages
        assert len(fwds) == 2
        assert [m["source_msg_ids"] for m in fwds] == [[11], [12]]
        assert all(m["peer_id"] == 2002 for m in fwds)
        assert all(m["reply_to_top_id"] == 42 for m in fwds)
        assert all(m["silent"] is True for m in fwds)


def test_f21_t1_dry_run_and_desc_perform_no_writes(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`forward --dry-run --desc` previews forwarding without mutating cluster messages."""
    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2002] = MockChannel(
            id=2002,
            access_hash=333344445555,
            title="Target Channel",
            username="targetchan",
        )
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster,
            file_id=21006,
            dc_id=2,
            size=32_768,
            seed=225,
            chat_id=2001,
            msg_id=11,
            file_name="dry1.bin",
        )
        seed_file(
            cluster,
            file_id=21007,
            dc_id=2,
            size=32_768,
            seed=226,
            chat_id=2001,
            msg_id=12,
            file_name="dry2.bin",
        )

        runner.run(
            [
                "forward",
                "--from",
                "https://t.me/c/2001/11",
                "--from",
                "https://t.me/c/2001/12",
                "--to",
                "targetchan",
                "--dry-run",
                "--desc",
            ],
            env=env,
            check=True,
        )

        assert not cluster.state.forwarded_messages
        assert not cluster.state.sent_media
        assert not cluster.state.uploaded_parts
