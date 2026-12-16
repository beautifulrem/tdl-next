"""Feature F14 (Tier 1): Message URL & JSON export streaming parsers."""

from __future__ import annotations

import json
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import write_chat_export_json
from harness.mock_dc_client import MockChannel, MockMessage
from helpers_cluster import (
    assert_file_hashes,
    authenticated_cluster,
    seed_file,
)

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1


def _assert_downloaded_hashes(dl_dir: Path, expected: list[str]) -> None:
    assert_file_hashes((p for p in dl_dir.rglob("*") if p.is_file()), expected)


@pytest.mark.parametrize(
    ("cases", "first_file", "first_seed"),
    [
        pytest.param(
            [
                (11, "pub11.bin", "https://t.me/testchannel/11"),
                (12, "prev12.bin", "https://t.me/s/testchannel/12"),
            ],
            14101,
            41,
            id="public-and-preview",
        ),
        pytest.param(
            [
                (11, "priv11.bin", "https://t.me/c/2001/11"),
                (12, "priv12.bin", "t.me/c/2001/12/"),
                (13, "tgme13.bin", "https://telegram.me/testchannel/13"),
                (14, "tgdog14.bin", "https://telegram.dog/testchannel/14"),
                (15, "tguri15.bin", "tg://privatepost?channel=2001&post=15"),
            ],
            14103,
            43,
            id="private-and-alternate-domains",
        ),
    ],
)
def test_f14_t1_downloads_from_message_urls(
    runner: TdlRunner,
    sandbox: Sandbox,
    cases: list[tuple[int, str, str]],
    first_file: int,
    first_seed: int,
) -> None:
    with authenticated_cluster(runner, pty=True) as (cluster, env):
        expected: list[str] = []
        args = ["dl"]
        for index, (msg_id, name, url) in enumerate(cases):
            _, digest = seed_file(
                cluster,
                dc_id=1,
                file_id=first_file + index,
                file_name=name,
                size=4096,
                seed=first_seed + index,
                msg_id=msg_id,
            )
            expected.append(digest)
            args.extend(["-u", url])

        dl_dir = sandbox.workdir / "dl_links"
        dl_dir.mkdir()
        runner.run([*args, "-d", str(dl_dir)], env=env).assert_ok()
        _assert_downloaded_hashes(dl_dir, expected)


def test_f14_t1_parses_topic_thread_and_comment_urls(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with authenticated_cluster(runner, pty=True) as (cluster, env):
        _, h11 = seed_file(
            cluster,
            dc_id=1,
            file_id=14108,
            file_name="topic_pub.bin",
            size=4096,
            seed=48,
            msg_id=11,
        )
        _, h12 = seed_file(
            cluster,
            dc_id=1,
            file_id=14109,
            file_name="topic_priv.bin",
            size=4096,
            seed=49,
            msg_id=12,
        )
        _, h13 = seed_file(
            cluster,
            dc_id=1,
            file_id=14110,
            file_name="thread_q.bin",
            size=4096,
            seed=50,
            msg_id=13,
        )
        cluster.state.messages[2001].append(
            MockMessage(
                id=14,
                peer_channel_id=2001,
                peer_user_id=None,
                date=1700000090,
                text="Post 14",
            )
        )
        cluster.state.channels[2001].linked_chat_id = 2002
        cluster.state.channels[2002] = MockChannel(
            id=2002,
            access_hash=333344445555,
            title="Linked Discussion",
            username="linkeddisc",
            megagroup=True,
            broadcast=False,
            participants=[cluster.state.self_user],
        )
        _, h15 = seed_file(
            cluster,
            dc_id=1,
            reply_to_msg_id=14,
            file_id=14111,
            file_name="comment_q.bin",
            size=4096,
            seed=51,
            chat_id=2002,
            msg_id=15,
        )

        dl_dir = sandbox.workdir / "dl_topics"
        dl_dir.mkdir(parents=True, exist_ok=True)
        # Specifically exercises `https://t.me/c/<id>/<msg>?comment=<cid>` (fixes Go `tutil.go` `"c"` bug)
        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/5/11",
                "-u",
                "https://t.me/c/2001/5/12",
                "-u",
                "https://t.me/c/2001/13?thread=5",
                "-u",
                "https://t.me/c/2001/14?comment=15",
                "-d",
                str(dl_dir),
            ],
            env=env,
        ).assert_ok()
        _assert_downloaded_hashes(dl_dir, [h11, h12, h13, h15])


def test_f14_t1_downloads_from_tdl_chat_export_json(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with authenticated_cluster(runner, pty=True) as (cluster, env):
        _, h11 = seed_file(
            cluster,
            dc_id=1,
            file_id=14112,
            file_name="a.bin",
            size=4096,
            seed=52,
            msg_id=11,
        )
        seed_file(
            cluster,
            dc_id=1,
            file_id=14113,
            file_name="unused.bin",
            size=4096,
            seed=53,
            msg_id=12,
        )

        export_json = write_chat_export_json(
            sandbox.workdir / "tdln-export.json",
            chat_id=2001,
            desktop_format=False,
            messages=[
                {"id": 11, "type": "message", "file": "a.bin"},
                {"id": 12, "type": "message", "file": ""},
            ],
        )

        dl_dir = sandbox.workdir / "dl_export"
        dl_dir.mkdir(parents=True, exist_ok=True)
        runner.run(
            ["dl", "-f", str(export_json), "-d", str(dl_dir)], env=env
        ).assert_ok()
        _assert_downloaded_hashes(dl_dir, [h11])

        # An explicit -f path whose name looks like an @peer must still be a file.
        special = export_json.with_name("@channel.json")
        export_json.rename(special)
        second = sandbox.workdir / "special"
        runner.run(
            ["dl", "-f", special.name, "-d", str(second)],
            env=env,
            cwd=sandbox.workdir,
        ).assert_ok()
        _assert_downloaded_hashes(second, [h11])


def test_f14_t1_downloads_from_desktop_result_json(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with authenticated_cluster(runner, pty=True) as (cluster, env):
        _, h_photo = seed_file(
            cluster,
            dc_id=1,
            file_id=14114,
            file_name="p.jpg",
            size=4096,
            seed=54,
            msg_id=11,
            mime_type="image/jpeg",
        )
        _, h_doc = seed_file(
            cluster,
            dc_id=1,
            file_id=14115,
            file_name="f.bin",
            size=4096,
            seed=55,
            msg_id=12,
        )

        desktop_json = write_chat_export_json(
            sandbox.workdir / "result.json",
            chat_id=2001,
            desktop_format=True,
            messages=[
                {
                    "id": 10,
                    "type": "service",
                    "actor": "Admin",
                    "action": "create_channel",
                },
                {"id": 11, "type": "message", "photo": "photos/p.jpg", "text": ""},
                {"id": 12, "type": "message", "file": "files/f.bin", "text": "doc"},
                {"id": 13, "type": "message", "text": "text only without media"},
            ],
        )

        dl_dir = sandbox.workdir / "dl_desktop"
        dl_dir.mkdir(parents=True, exist_ok=True)
        runner.run(
            ["dl", "-f", str(desktop_json), "-d", str(dl_dir)], env=env
        ).assert_ok()
        _assert_downloaded_hashes(dl_dir, [h_photo, h_doc])


def test_f14_t1_chat_export_produces_valid_streaming_json_and_roundtrips_into_dl(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with authenticated_cluster(runner, pty=True) as (cluster, env):
        expected_hashes: list[str] = []
        for idx in range(5):
            mid = 11 + idx
            _, h = seed_file(
                cluster,
                dc_id=1,
                file_id=14120 + idx,
                file_name=f"stream_{idx}.bin",
                size=4096,
                seed=60 + idx,
                msg_id=mid,
                text=f"Item {idx}",
            )
            expected_hashes.append(h)

        exp_file = sandbox.workdir / "stream_export.json"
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
                "--with-content",
                "-o",
                str(exp_file),
            ],
            env=env,
        ).assert_ok()

        payload = json.loads(exp_file.read_text(encoding="utf-8"))
        assert payload["id"] == 2001
        exported_msgs = payload["messages"]
        assert len(exported_msgs) >= 5
        assert all("date" in m and "text" in m for m in exported_msgs)

        dl_dir = sandbox.workdir / "dl_roundtrip"
        dl_dir.mkdir(parents=True, exist_ok=True)
        runner.run(["dl", "-f", str(exp_file), "-d", str(dl_dir)], env=env).assert_ok()
        _assert_downloaded_hashes(dl_dir, expected_hashes)
