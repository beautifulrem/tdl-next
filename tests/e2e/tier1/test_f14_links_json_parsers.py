"""Feature F14 (Tier 1): Message URL & JSON export streaming parsers."""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import write_chat_export_json
from harness.mock_dc_client import MockChannel, MockMessage, MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster
from helpers_state import seed_mock_media

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1


def _assert_downloaded_hashes(dl_dir: Path, expected_hashes: set[str]) -> None:
    files = [
        p for p in dl_dir.rglob("*") if p.is_file() and not p.name.endswith(".part")
    ]
    actual = {hashlib.sha256(p.read_bytes()).hexdigest() for p in files}
    assert actual == expected_hashes, f"Expected hashes {expected_hashes}, got {actual}"


def test_f14_t1_parses_public_username_and_preview_urls(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        _, _, h11 = seed_mock_media(
            cluster, file_id=14101, file_name="pub11.bin", size=4096, seed=41, msg_id=11
        )
        _, _, h12 = seed_mock_media(
            cluster,
            file_id=14102,
            file_name="prev12.bin",
            size=4096,
            seed=42,
            msg_id=12,
        )

        dl_dir = sandbox.workdir / "dl_pub"
        dl_dir.mkdir(parents=True, exist_ok=True)
        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "-u",
                "https://t.me/s/testchannel/12",
                "-d",
                str(dl_dir),
            ],
            env=env,
        ).assert_ok()
        _assert_downloaded_hashes(dl_dir, {h11, h12})


def test_f14_t1_parses_private_channel_c_url_and_schemeless_telegram_domains(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        _, _, h11 = seed_mock_media(
            cluster,
            file_id=14103,
            file_name="priv11.bin",
            size=4096,
            seed=43,
            msg_id=11,
        )
        _, _, h12 = seed_mock_media(
            cluster,
            file_id=14104,
            file_name="priv12.bin",
            size=4096,
            seed=44,
            msg_id=12,
        )
        _, _, h13 = seed_mock_media(
            cluster,
            file_id=14105,
            file_name="tgme13.bin",
            size=4096,
            seed=45,
            msg_id=13,
        )
        _, _, h14 = seed_mock_media(
            cluster,
            file_id=14106,
            file_name="tgdog14.bin",
            size=4096,
            seed=46,
            msg_id=14,
        )
        _, _, h15 = seed_mock_media(
            cluster,
            file_id=14107,
            file_name="tguri15.bin",
            size=4096,
            seed=47,
            msg_id=15,
        )

        dl_dir = sandbox.workdir / "dl_domains"
        dl_dir.mkdir(parents=True, exist_ok=True)
        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "-u",
                "t.me/c/2001/12/",
                "-u",
                "https://telegram.me/testchannel/13",
                "-u",
                "https://telegram.dog/testchannel/14",
                "-u",
                "tg://privatepost?channel=2001&post=15",
                "-d",
                str(dl_dir),
            ],
            env=env,
        ).assert_ok()
        _assert_downloaded_hashes(dl_dir, {h11, h12, h13, h14, h15})


def test_f14_t1_parses_topic_thread_and_comment_urls(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        _, _, h11 = seed_mock_media(
            cluster,
            file_id=14108,
            file_name="topic_pub.bin",
            size=4096,
            seed=48,
            msg_id=11,
        )
        _, _, h12 = seed_mock_media(
            cluster,
            file_id=14109,
            file_name="topic_priv.bin",
            size=4096,
            seed=49,
            msg_id=12,
        )
        _, _, h13 = seed_mock_media(
            cluster,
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
        msg15, _, h15 = seed_mock_media(
            cluster,
            file_id=14111,
            file_name="comment_q.bin",
            size=4096,
            seed=51,
            chat_id=2002,
            msg_id=15,
        )
        msg15.reply_to_msg_id = 14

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
        actual_hashes = {
            hashlib.sha256(p.read_bytes()).hexdigest()
            for p in dl_dir.rglob("*")
            if p.is_file() and not p.name.endswith(".part")
        }
        assert {h11, h12, h13, h15}.issubset(actual_hashes)
        assert h15 in actual_hashes


def test_f14_t1_downloads_from_tdl_chat_export_json(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        _, _, h11 = seed_mock_media(
            cluster, file_id=14112, file_name="a.bin", size=4096, seed=52, msg_id=11
        )
        seed_mock_media(
            cluster,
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
        _assert_downloaded_hashes(dl_dir, {h11})

        # An explicit -f path whose name looks like an @peer must still be a file.
        special = export_json.with_name("@channel.json")
        export_json.rename(special)
        second = sandbox.workdir / "special"
        runner.run(
            ["dl", "-f", special.name, "-d", str(second)],
            env=env,
            cwd=sandbox.workdir,
        ).assert_ok()
        _assert_downloaded_hashes(second, {h11})


def test_f14_t1_downloads_from_desktop_result_json(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        _, _, h_photo = seed_mock_media(
            cluster,
            file_id=14114,
            file_name="p.jpg",
            size=4096,
            seed=54,
            msg_id=11,
            mime_type="image/jpeg",
        )
        _, _, h_doc = seed_mock_media(
            cluster,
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
        _assert_downloaded_hashes(dl_dir, {h_photo, h_doc})


def test_f14_t1_chat_export_produces_valid_streaming_json_and_roundtrips_into_dl(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        expected_hashes: set[str] = set()
        for idx in range(5):
            mid = 11 + idx
            _, _, h = seed_mock_media(
                cluster,
                file_id=14120 + idx,
                file_name=f"stream_{idx}.bin",
                size=4096,
                seed=60 + idx,
                msg_id=mid,
                text=f"Item {idx}",
            )
            expected_hashes.add(h)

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
