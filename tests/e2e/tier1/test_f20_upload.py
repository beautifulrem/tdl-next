from __future__ import annotations

import wave
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import write_media_file
from harness.mock_dc_client import MultiDcMockCluster
from helpers_cluster import (
    bootstrap_authenticated_cluster,
    reassemble_uploaded_parts,
    sha256_bytes,
    sha256_file,
)
from helpers_media import make_minimal_h264_mp4, make_minimal_jpeg

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1

# Minimal valid 1x1 RGB PNG.
_MINIMAL_PNG = (
    b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01"
    b"\x08\x02\x00\x00\x00\x90wS\xde\x00\x00\x00\x0cIDATx\x9cc```\x00\x00"
    b"\x00\x04\x00\x01\xf6\x178U\x00\x00\x00\x00IEND\xaeB`\x82"
)


def test_f20_t1_up_alias_small_file_save_file_part(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`tdl up` uploads <=10 MiB files via upload.saveFilePart with byte-exact SHA-256."""
    src_path, expected_sha = write_media_file(
        sandbox.workdir / "small.bin", 128 * 1024, seed=201
    )

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        cluster.state.audit_log.clear()

        runner.run(
            ["up", "-p", str(src_path), "-c", "testchannel"],
            env=env,
            check=True,
        )

        rpcs = [e.rpc_name for e in cluster.state.audit_log]
        assert "upload.saveFilePart" in rpcs
        assert "upload.saveBigFilePart" not in rpcs
        assert len(cluster.state.sent_media) == 1
        assert cluster.state.sent_media[0]["rpc"] == "messages.sendMedia"
        assert len(cluster.state.uploaded_parts) == 1
        fid = next(iter(cluster.state.uploaded_parts))
        assert sha256_bytes(reassemble_uploaded_parts(cluster, fid)) == expected_sha


def test_f20_t1_upload_alias_big_file_uses_save_big_file_part(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`tdl upload` uploads >10 MiB files via upload.saveBigFilePart with byte-exact SHA-256."""
    src_path, expected_sha = write_media_file(
        sandbox.workdir / "big.bin", 11 * 1024 * 1024, seed=202
    )

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        cluster.state.audit_log.clear()

        runner.run(
            ["upload", "-p", str(src_path), "-c", "testchannel"],
            env=env,
            timeout=60.0,
            check=True,
        )

        rpcs = [e.rpc_name for e in cluster.state.audit_log]
        assert "upload.saveBigFilePart" in rpcs
        assert len(cluster.state.sent_media) == 1
        assert len(cluster.state.uploaded_parts) == 1
        fid = next(iter(cluster.state.uploaded_parts))
        assert sha256_bytes(reassemble_uploaded_parts(cluster, fid)) == expected_sha


def test_f20_t1_group_album_le10_and_gt10_splitting(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`up --group --photo` sends <=10 items as sendMultiMedia and splits >10 into batches."""
    album3_dir = sandbox.workdir / "album3"
    album3_dir.mkdir(parents=True, exist_ok=True)
    shas_3: set[str] = set()
    for idx in range(3):
        p = album3_dir / f"pic_{idx:02d}.jpg"
        data = make_minimal_jpeg(idx)
        p.write_bytes(data)
        shas_3.add(sha256_bytes(data))

    album11_dir = sandbox.workdir / "album11"
    album11_dir.mkdir(parents=True, exist_ok=True)
    shas_11: set[str] = set()
    for idx in range(11):
        p = album11_dir / f"img_{idx:02d}.jpg"
        data = make_minimal_jpeg(100 + idx)
        p.write_bytes(data)
        shas_11.add(sha256_bytes(data))

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)

        # 3-item album -> single sendMultiMedia call.
        runner.run(
            ["up", "-p", str(album3_dir), "-c", "testchannel", "--group", "--photo"],
            env=env,
            check=True,
        )
        assert len(cluster.state.sent_media) == 1
        assert cluster.state.sent_media[0]["rpc"] == "messages.sendMultiMedia"
        uploaded_3 = {
            sha256_bytes(reassemble_uploaded_parts(cluster, fid))
            for fid in cluster.state.uploaded_parts
        }
        assert uploaded_3 == shas_3

        # 11-item album -> split into 10-item sendMultiMedia + 1 sendMedia (2+ send calls).
        cluster.state.sent_media.clear()
        cluster.state.uploaded_parts.clear()
        runner.run(
            ["up", "-p", str(album11_dir), "-c", "testchannel", "--group", "--photo"],
            env=env,
            check=True,
        )
        assert len(cluster.state.sent_media) >= 2
        send_rpcs = [m["rpc"] for m in cluster.state.sent_media]
        assert "messages.sendMultiMedia" in send_rpcs
        assert "messages.sendMedia" in send_rpcs
        uploaded_11 = {
            sha256_bytes(reassemble_uploaded_parts(cluster, fid))
            for fid in cluster.state.uploaded_parts
        }
        assert uploaded_11 == shas_11


def test_f20_t1_audio_duration_and_document_fallback(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    wav = sandbox.workdir / "tone.wav"
    with wave.open(str(wav), "wb") as audio:
        audio.setparams((1, 2, 8000, 0, "NONE", "not compressed"))
        audio.writeframes(bytes(7 * 8000 * 2))

    mp3 = sandbox.workdir / "tone.mp3"
    # 268 MPEG-1 Layer III frames at 44.1 kHz, 1152 samples per frame.
    mp3.write_bytes((b"\xff\xfb\x90\x00" + bytes(413)) * 268)
    invalid = sandbox.workdir / "invalid.mp3"
    invalid.write_bytes(b"ID3" + bytes(32))

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        for path in (wav, mp3, invalid):
            runner.run(
                ["up", "-p", str(path), "-c", "testchannel"], env=env, check=True
            )
        records = cluster.state.sent_media
        assert [item["audio_duration_secs"] for item in records] == [7, 7, None]
        assert records[2]["has_audio_meta"] is False


def test_f20_t1_thumb_sidecar_pairing_and_mp4_metadata(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`<stem>.thumb` sidecars pair with main MP4 without being sent as standalone messages."""
    media_dir: Path = sandbox.workdir / "video_pkg"
    media_dir.mkdir(parents=True, exist_ok=True)
    mp4_bytes = make_minimal_h264_mp4()
    mp4_path = media_dir / "clip.mp4"
    thumb_path = media_dir / "clip.thumb"
    mp4_path.write_bytes(mp4_bytes)
    thumb_path.write_bytes(_MINIMAL_PNG)

    mp4_sha = sha256_file(mp4_path)
    thumb_sha = sha256_file(thumb_path)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        runner.run(
            ["up", "-p", str(media_dir), "-c", "testchannel"],
            env=env,
            check=True,
        )

        assert len(cluster.state.sent_media) == 1
        sent = cluster.state.sent_media[0]
        assert sent["rpc"] == "messages.sendMedia"
        assert sent["has_thumb"] is True
        assert sent["has_video_meta"] is True
        assert sent["supports_streaming"] is True
        assert len(cluster.state.uploaded_parts) == 2
        uploaded_shas = {
            sha256_bytes(reassemble_uploaded_parts(cluster, fid))
            for fid in cluster.state.uploaded_parts
        }
        assert uploaded_shas == {mp4_sha, thumb_sha}


def test_f20_t1_caption_html_and_rm_post_confirm(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`up -c` with HTML `--caption` and `--rm` deletes source only after confirmation."""
    note_path, expected_sha = write_media_file(
        sandbox.workdir / "report.txt", 32 * 1024, seed=205
    )

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        runner.run(
            [
                "up",
                "-p",
                str(note_path),
                "-c",
                "testchannel",
                "--caption",
                "<b>report.txt</b>",
                "--rm",
            ],
            env=env,
            check=True,
        )

        assert len(cluster.state.sent_media) == 1
        sent = cluster.state.sent_media[0]
        assert sent["caption"] == "report.txt"
        assert {"kind": "bold", "offset": 0, "length": len("report.txt")} in sent[
            "entities"
        ]
        assert len(cluster.state.uploaded_parts) == 1
        fid = next(iter(cluster.state.uploaded_parts))
        assert sha256_bytes(reassemble_uploaded_parts(cluster, fid)) == expected_sha
        assert not note_path.exists()
