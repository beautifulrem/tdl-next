"""Tier 3 Pair 5: Upload (`--group`, `.thumb`, `--photo`, MP4 metadata) + `-c`/`--topic` + `--caption` + `--rm`."""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from harness.fixtures import write_media_file
from harness.mock_dc_client import FaultRule, MultiDcMockCluster
from helpers_cluster import (
    bootstrap_authenticated_cluster,
    reassemble_uploaded_parts,
    sha256_bytes,
    sha256_file,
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

    img1 = pkg_dir / "img1.jpg"
    img2 = pkg_dir / "img2.jpg"
    mp4 = pkg_dir / "clip.mp4"
    thumb = pkg_dir / "clip.thumb"

    img1_bytes = make_minimal_jpeg(1)
    img2_bytes = make_minimal_jpeg(2)
    mp4_bytes = make_minimal_h264_mp4()
    thumb_bytes = make_minimal_jpeg(99)

    img1.write_bytes(img1_bytes)
    img2.write_bytes(img2_bytes)
    mp4.write_bytes(mp4_bytes)
    thumb.write_bytes(thumb_bytes)

    expected_shas = {
        sha256_bytes(img1_bytes),
        sha256_bytes(img2_bytes),
        sha256_bytes(mp4_bytes),
        sha256_bytes(thumb_bytes),
    }

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        cluster.state.audit_log.clear()

        runner.run(
            [
                "up",
                "-p",
                str(pkg_dir),
                "-i",
                "mp4",
                "--photo",
                "--rm",
                "-c",
                "testchannel",
                "--topic",
                "7",
                "--caption",
                "CLIP video/mp4",
            ],
            env=env,
            timeout=25.0,
            check=True,
        )
        runner.run(
            [
                "up",
                "-p",
                str(pkg_dir),
                "-i",
                "jpg",
                "--group",
                "--photo",
                "--rm",
                "-c",
                "testchannel",
                "--caption",
                "IMG1 image/jpeg",
            ],
            env=env,
            timeout=25.0,
            check=True,
        )

        assert cluster.state.sent_media, "Expected sendMedia/sendMultiMedia RPCs"
        assert any(
            m["rpc"] == "messages.sendMultiMedia" for m in cluster.state.sent_media
        )
        mp4_sends = [
            m
            for m in cluster.state.sent_media
            if m.get("reply_to_top_id") == 7 or m.get("reply_to_msg_id") == 7
        ]
        assert mp4_sends, (
            f"Expected MP4 routed to Thread 7, got {cluster.state.sent_media}"
        )

        all_captions = " ".join(
            [str(m.get("caption", "")) for m in cluster.state.sent_media]
            + [c for m in cluster.state.sent_media for c in m.get("captions", [])]
        )
        assert "CLIP video/mp4" in all_captions and "IMG1 image/jpeg" in all_captions

        uploaded_shas = {
            sha256_bytes(reassemble_uploaded_parts(cluster, fid))
            for fid in cluster.state.uploaded_parts
        }
        assert uploaded_shas == expected_shas

        for local_file in (img1, img2, mp4, thumb):
            assert not local_file.exists(), (
                f"Expected {local_file.name} removed after confirmed send"
            )


def test_t3_upload_rm_preserves_files_and_thumbs_on_send_failure(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """`up -c --group --rm --caption` preserves local media and `.thumb` sidecars on RPC failure."""
    pkg_dir = sandbox.workdir / "fail_pkg"
    pkg_dir.mkdir(parents=True, exist_ok=True)

    img1 = pkg_dir / "img1.jpg"
    mp4 = pkg_dir / "clip.mp4"
    thumb = pkg_dir / "clip.thumb"

    img1.write_bytes(make_minimal_jpeg(10))
    mp4.write_bytes(make_minimal_h264_mp4())
    thumb.write_bytes(make_minimal_jpeg(11))

    sha_img1 = sha256_file(img1)
    sha_mp4 = sha256_file(mp4)
    sha_thumb = sha256_file(thumb)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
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
        assert img1.is_file() and sha256_file(img1) == sha_img1
        assert mp4.is_file() and sha256_file(mp4) == sha_mp4
        assert thumb.is_file() and sha256_file(thumb) == sha_thumb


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

        runner.run(
            [
                "up",
                "-p",
                str(pkg_dir),
                "-i",
                "jpg",
                "-c",
                "testchannel",
            ],
            env=env,
            timeout=25.0,
            check=True,
        )
        runner.run(
            [
                "up",
                "-p",
                str(pkg_dir),
                "-i",
                "mp4",
                "-c",
                "cjkchannel",
            ],
            env=env,
            timeout=25.0,
            check=True,
        )

        assert len(cluster.state.sent_media) == 2
        peer_ids = {m["peer_id"] for m in cluster.state.sent_media}
        assert peer_ids == {2001, 2002}, (
            f"Expected routing to 2001 & 2002, got {cluster.state.sent_media}"
        )

        uploaded_shas = {
            sha256_bytes(reassemble_uploaded_parts(cluster, fid))
            for fid in cluster.state.uploaded_parts
        }
        assert sha256_bytes(jpg_bytes) in uploaded_shas
        assert sha256_bytes(mp4_bytes) in uploaded_shas
        assert skip_sha not in uploaded_shas
