"""Tier 3 Pair 5: Upload (`--group`, `.thumb`, `--photo`, MP4 metadata) + `-c`/`--topic` + `--caption` + `--rm`."""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from harness.fixtures import write_media_file
from harness.mock_dc_client import FaultRule, MultiDcMockCluster
from helpers_cluster import (
    authenticated_cluster,
    bootstrap_authenticated_cluster,
    sha256_bytes,
    sha256_file,
    uploaded_hashes,
)
from helpers_media import make_minimal_h264_mp4, make_minimal_jpeg
from helpers_pty import seed_m4_channels

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier3


def test_t3_upload_group_album_thumb_mp4_photo_topic_caption_rm(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """`up -c --topic --group --photo --rm --caption` pairs `.thumb`, sends album & topic item, and removes sources."""
    pkg_dir = sandbox.workdir / "upload_pkg"
    pkg_dir.mkdir(parents=True, exist_ok=True)

    media = {
        "img1.jpg": make_minimal_jpeg(1),
        "img2.jpg": make_minimal_jpeg(2),
        "clip.mp4": make_minimal_h264_mp4(),
        "clip.thumb": make_minimal_jpeg(99),
    }
    for name, data in media.items():
        (pkg_dir / name).write_bytes(data)

    with authenticated_cluster(runner) as (cluster, env):
        for ext, options, caption in (
            ("mp4", ["--topic", "7"], "CLIP video/mp4"),
            ("jpg", ["--group"], "IMG1 image/jpeg"),
        ):
            runner.run(
                [
                    "up",
                    "-p",
                    str(pkg_dir),
                    "-i",
                    ext,
                    "--photo",
                    "--rm",
                    "-c",
                    "testchannel",
                    *options,
                    "--caption",
                    caption,
                ],
                env=env,
                timeout=25,
                check=True,
            )

        video, album = cluster.state.sent_media
        assert video["rpc"] == "messages.sendMedia"
        assert video["reply_to_msg_id"] == 7
        assert video["has_thumb"] and video["has_video_meta"]
        assert video["caption"] == "CLIP video/mp4"
        assert album["rpc"] == "messages.sendMultiMedia"
        assert "IMG1 image/jpeg" in album["captions"]
        assert uploaded_hashes(cluster) == sorted(map(sha256_bytes, media.values()))
        for name in media:
            assert not (pkg_dir / name).exists()


def test_t3_upload_rm_preserves_files_and_thumbs_on_send_failure(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """`up -c --group --rm --caption` preserves local media and `.thumb` sidecars on RPC failure."""
    pkg_dir = sandbox.workdir / "fail_pkg"
    pkg_dir.mkdir(parents=True, exist_ok=True)

    media = {
        "img1.jpg": make_minimal_jpeg(10),
        "clip.mp4": make_minimal_h264_mp4(),
        "clip.thumb": make_minimal_jpeg(11),
    }
    for name, data in media.items():
        (pkg_dir / name).write_bytes(data)

    with authenticated_cluster(runner) as (cluster, env):
        for rpc in ("messages.sendMultiMedia", "messages.sendMedia"):
            cluster.faults.add_rule(
                FaultRule(
                    rpc_name=rpc,
                    action="rpc_error",
                    error_code=500,
                    error_message="RPC_CALL_FAIL",
                    remaining=None,
                )
            )

        res = runner.run(
            [
                "up",
                "-p",
                str(pkg_dir),
                "--group",
                "--rm",
                "-c",
                "testchannel",
                "--caption",
                "FileName",
            ],
            env=env,
            timeout=20.0,
        )
        assert res.returncode != 0
        assert any("RPC_CALL_FAIL" in item for item in cluster.faults.triggered_history)
        assert not cluster.state.sent_media
        for name, data in media.items():
            assert (pkg_dir / name).read_bytes() == data


def test_t3_upload_thumb_sidecar_not_uploaded_standalone_and_ext_filter_routing(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """`.thumb` sidecars never upload standalone, `-i jpg`/`-i mp4` skips `.txt`, and `-c` routes per extension."""
    pkg_dir = sandbox.workdir / "filter_route_pkg"
    pkg_dir.mkdir(parents=True, exist_ok=True)

    jpg_path = pkg_dir / "a.jpg"
    thumb_path = pkg_dir / "a.thumb"
    mp4_path = pkg_dir / "b.mp4"
    skip_path, skip_sha = write_media_file(pkg_dir / "skip.txt", 4096, seed=330)

    jpg_bytes = make_minimal_jpeg(21)
    thumb_bytes = make_minimal_jpeg(22)
    mp4_bytes = make_minimal_h264_mp4()

    jpg_path.write_bytes(jpg_bytes)
    thumb_path.write_bytes(thumb_bytes)
    mp4_path.write_bytes(mp4_bytes)
    assert skip_path.is_file()

    with MultiDcMockCluster() as cluster:
        seed_m4_channels(cluster)
        env = bootstrap_authenticated_cluster(runner, cluster)

        for ext, channel in [("jpg", "testchannel"), ("mp4", "cjkchannel")]:
            runner.run(
                ["up", "-p", str(pkg_dir), "-i", ext, "-c", channel],
                env=env,
                timeout=25,
                check=True,
            )

        image, video = cluster.state.sent_media
        assert (image["peer_id"], video["peer_id"]) == (2001, 2002)
        assert image["has_thumb"] and not video["has_thumb"]
        hashes = uploaded_hashes(cluster)
        assert hashes == sorted(map(sha256_bytes, (jpg_bytes, mp4_bytes, thumb_bytes)))
        assert skip_sha not in hashes
        assert sha256_file(skip_path) == skip_sha
