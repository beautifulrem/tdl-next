from __future__ import annotations

import wave
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import write_media_file
from helpers_cluster import (
    authenticated_cluster,
    sha256_bytes,
    sha256_file,
    uploaded_hashes,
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


@pytest.mark.parametrize(
    ("command", "size", "rpc"),
    [
        ("up", 128 * 1024, "upload.saveFilePart"),
        ("up", 10 * 1024**2, "upload.saveFilePart"),
        ("upload", 10 * 1024**2 + 1, "upload.saveBigFilePart"),
        ("upload", 11 * 1024**2, "upload.saveBigFilePart"),
    ],
)
def test_f20_t1_upload_aliases_and_part_rpc(
    runner: TdlRunner, sandbox: Sandbox, command: str, size: int, rpc: str
) -> None:
    path, expected_sha = write_media_file(
        sandbox.workdir / "source.bin", size, seed=201
    )
    with authenticated_cluster(runner) as (cluster, env):
        cluster.clear_audit()
        runner.run(
            [command, "-p", str(path), "-c", "testchannel"],
            env=env,
            timeout=60,
            check=True,
        )
        part_rpcs = {"upload.saveFilePart", "upload.saveBigFilePart"}
        assert set(cluster.state.rpc_names) & part_rpcs == {rpc}
        assert [msg["rpc"] for msg in cluster.state.sent_media] == [
            "messages.sendMedia"
        ]
        assert uploaded_hashes(cluster) == [expected_sha]


@pytest.mark.parametrize("count", [3, 10, 11])
def test_f20_t1_group_album_splitting(
    runner: TdlRunner, sandbox: Sandbox, count: int
) -> None:
    album = sandbox.workdir / "album"
    album.mkdir()
    hashes = []
    for idx in range(count):
        data = make_minimal_jpeg(idx)
        (album / f"pic_{idx:02d}.jpg").write_bytes(data)
        hashes.append(sha256_bytes(data))

    with authenticated_cluster(runner) as (cluster, env):
        runner.run(
            ["up", "-p", str(album), "-c", "testchannel", "--group", "--photo"],
            env=env,
            check=True,
        )
        sent = cluster.state.sent_media
        assert sent[0]["rpc"] == "messages.sendMultiMedia"
        assert len(sent[0]["msg_ids"]) == min(count, 10)
        assert [m["rpc"] for m in sent[1:]] == (
            ["messages.sendMedia"] if count == 11 else []
        )
        assert uploaded_hashes(cluster) == sorted(hashes)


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

    with authenticated_cluster(runner) as (cluster, env):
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

    with authenticated_cluster(runner) as (cluster, env):
        runner.run(
            ["up", "-p", str(media_dir), "-c", "testchannel"],
            env=env,
            check=True,
        )

        (sent,) = cluster.state.sent_media
        assert sent["rpc"] == "messages.sendMedia"
        assert sent["has_thumb"] is True
        assert sent["has_video_meta"] is True
        assert sent["supports_streaming"] is True
        assert uploaded_hashes(cluster) == sorted({mp4_sha, thumb_sha})


def test_f20_t1_caption_html_and_rm_post_confirm(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`up -c` with HTML `--caption` and `--rm` deletes source only after confirmation."""
    note_path, expected_sha = write_media_file(
        sandbox.workdir / "report.txt", 32 * 1024, seed=205
    )

    with authenticated_cluster(runner) as (cluster, env):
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

        (sent,) = cluster.state.sent_media
        assert sent["caption"] == "report.txt"
        assert {"kind": "bold", "offset": 0, "length": len("report.txt")} in sent[
            "entities"
        ]
        assert uploaded_hashes(cluster) == [expected_sha]
        assert not note_path.exists()
