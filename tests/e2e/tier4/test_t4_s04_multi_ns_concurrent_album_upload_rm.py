"""Tier 4 Scenario 04: Multi-account concurrent album upload with .thumb, --photo, -c/--topic, --caption, --rm."""

from __future__ import annotations

from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import MockUser, MultiDcMockCluster
from helpers_cluster import (
    bootstrap_authenticated_cluster,
    sha256_bytes,
    uploaded_hashes,
)
from helpers_media import make_minimal_h264_mp4, make_minimal_jpeg

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier4


def _create_album_dir(base: Path, *, tag_base: int) -> set[str]:
    base.mkdir(parents=True, exist_ok=True)
    shas: set[str] = set()

    for idx in range(2):
        jpg_bytes = make_minimal_jpeg(tag_base + idx)
        (base / f"photo_{idx}.jpg").write_bytes(jpg_bytes)
        shas.add(sha256_bytes(jpg_bytes))

    mp4_bytes = make_minimal_h264_mp4()
    (base / "clip.mp4").write_bytes(mp4_bytes)
    shas.add(sha256_bytes(mp4_bytes))

    thumb_bytes = make_minimal_jpeg(tag_base + 50)
    (base / "clip.thumb").write_bytes(thumb_bytes)
    shas.add(sha256_bytes(thumb_bytes))
    return shas


def test_t4_s04_multi_ns_concurrent_album_upload_thumb_topic_caption_rm(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """E2E S04: Concurrent `-n work` & `-n personal` album uploads with --group, --photo, .thumb, -c, --topic, --caption, --rm."""
    work_dir = sandbox.workdir / "album_work"
    pers_dir = sandbox.workdir / "album_personal"
    expected_work = _create_album_dir(work_dir, tag_base=10)
    expected_pers = _create_album_dir(pers_dir, tag_base=100)
    all_expected_shas = sorted([*expected_work, *expected_pers])

    with MultiDcMockCluster() as cluster:
        cluster.state.self_user = MockUser(
            id=1001, username="work_user", phone="8613800001001"
        )
        env_work = bootstrap_authenticated_cluster(
            runner, cluster, ns="work", phone="+8613800001001"
        )
        cluster.state.self_user = MockUser(
            id=1002, username="personal_user", phone="8613800001002"
        )
        env_pers = bootstrap_authenticated_cluster(
            runner, cluster, ns="personal", phone="+8613800001002"
        )

        cluster.clear_audit()

        flags = [
            "--group",
            "--photo",
            "-c",
            "testchannel",
            "--topic",
            "3",
            "--caption",
            "album item",
            "--rm",
        ]
        jobs = [
            runner.spawn(["-n", ns, "up", "-p", str(folder), *flags], env=env)
            for ns, folder, env in (
                ("work", work_dir, env_work),
                ("personal", pers_dir, env_pers),
            )
        ]
        for proc in jobs:
            runner.collect(proc, timeout=30).assert_ok()

        assert uploaded_hashes(cluster) == all_expected_shas

        sent = cluster.state.sent_media
        assert len(sent) == 2
        for rec in sent:
            assert rec["rpc"] == "messages.sendMultiMedia"
            assert rec["peer_id"] == 2001
            assert rec["reply_to_msg_id"] == 3
            assert rec["reply_to_top_id"] is None
            assert "album item" in rec["captions"]
            assert rec["has_thumb"] is True
            assert rec["has_video_meta"] is True
            assert len(rec["msg_ids"]) == 3
            assert "photo" in rec["media_kinds"]

        # Source media files and paired `.thumb` sidecars removed only after confirmed upload & send.
        for folder in (work_dir, pers_dir):
            for fname in ("photo_0.jpg", "photo_1.jpg", "clip.mp4", "clip.thumb"):
                assert not (folder / fname).exists(), (
                    f"Expected {folder / fname} removed via --rm"
                )

        # Namespace isolation preserved after concurrent runs.
        acct_res = runner.run(["account", "ls", "--json"]).assert_ok()
        assert "work" in acct_res.stdout and "personal" in acct_res.stdout
        runner.run(
            ["-n", "work", "chat", "ls", "-o", "json"], env=cluster.dc_map_env()
        ).assert_ok()
        runner.run(
            ["-n", "personal", "chat", "ls", "-o", "json"], env=cluster.dc_map_env()
        ).assert_ok()
