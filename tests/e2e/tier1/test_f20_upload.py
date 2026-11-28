from __future__ import annotations

import struct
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

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1

# Minimal valid 1x1 baseline JPEG (SOI + APP0 + DQT + SOF0 + DHT + SOS + EOI).
_MINIMAL_JPEG = bytes.fromhex(
    "ffd8ffe000104a46494600010101004800480000"
    "ffdb004300030202030202030303030403030405"
    "0805050404050a070706080c0a0c0c0b0a0b0b0d"
    "0e12100d0e110e0b0b1016101113141515150c0f"
    "171816141812141514ffc0000b08000100010101"
    "1100ffc400140001000000000000000000000000"
    "00000009ffc40014100100000000000000000000"
    "000000000000ffda0008010100003f00d2cf20ffd9"
)

# Minimal valid 1x1 RGB PNG.
_MINIMAL_PNG = (
    b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01"
    b"\x08\x02\x00\x00\x00\x90wS\xde\x00\x00\x00\x0cIDATx\x9cc```\x00\x00"
    b"\x00\x04\x00\x01\xf6\x178U\x00\x00\x00\x00IEND\xaeB`\x82"
)


def _make_unique_jpeg(tag: int) -> bytes:
    """Insert a JPEG COM (0xFFFE) segment so each image is valid and has a unique SHA-256."""
    comment = f"tdl-e2e-photo-{tag:04d}".encode("ascii")
    com_seg = b"\xff\xfe" + struct.pack(">H", len(comment) + 2) + comment
    return _MINIMAL_JPEG[:-2] + com_seg + _MINIMAL_JPEG[-2:]


def _box(tag: bytes, payload: bytes) -> bytes:
    return struct.pack(">I", 8 + len(payload)) + tag + payload


def _full_box(tag: bytes, version: int, flags: int, payload: bytes) -> bytes:
    header = struct.pack(">I", ((version & 0xFF) << 24) | (flags & 0xFFFFFF))
    return _box(tag, header + payload)


def _build_minimal_h264_mp4() -> bytes:
    """Build a minimal valid ISO-BMFF MP4 with an H.264 video track (32x32, 1s)."""
    ftyp = _box(b"ftyp", b"isom" + struct.pack(">I", 512) + b"isomiso2avc1mp41")
    sps = bytes.fromhex("6742c00ada25b011000003000100000300020f1226a0")
    pps = bytes.fromhex("68ce0fc8")
    avcc_payload = (
        bytes([1, sps[1], sps[2], sps[3], 0xFF, 0xE1])
        + struct.pack(">H", len(sps))
        + sps
        + bytes([1])
        + struct.pack(">H", len(pps))
        + pps
    )
    avcc = _box(b"avcC", avcc_payload)
    avc1_body = (
        b"\x00" * 6
        + struct.pack(">H", 1)
        + b"\x00" * 16
        + struct.pack(">HH", 32, 32)
        + struct.pack(">II", 0x00480000, 0x00480000)
        + struct.pack(">I", 0)
        + struct.pack(">H", 1)
        + b"\x00" * 32
        + struct.pack(">Hh", 24, -1)
        + avcc
    )
    avc1 = _box(b"avc1", avc1_body)
    stsd = _full_box(b"stsd", 0, 0, struct.pack(">I", 1) + avc1)
    stts = _full_box(b"stts", 0, 0, struct.pack(">III", 1, 1, 1000))
    stsc = _full_box(b"stsc", 0, 0, struct.pack(">IIII", 1, 1, 1, 1))
    sample = b"\x00\x00\x00\x08\x65\x88\x84\x3a\x26\x28\x00\x09"
    stsz = _full_box(b"stsz", 0, 0, struct.pack(">III", 0, 1, len(sample)))
    mdat = _box(b"mdat", sample)

    # Placeholder stco offset updated once moov size is known.
    def _assemble(chunk_offset: int) -> bytes:
        stco = _full_box(b"stco", 0, 0, struct.pack(">II", 1, chunk_offset))
        stbl = _box(b"stbl", stsd + stts + stsc + stsz + stco)
        url_box = _full_box(b"url ", 0, 1, b"")
        dref = _full_box(b"dref", 0, 0, struct.pack(">I", 1) + url_box)
        dinf = _box(b"dinf", dref)
        vmhd = _full_box(b"vmhd", 0, 1, b"\x00" * 8)
        minf = _box(b"minf", vmhd + dinf + stbl)
        mdhd = _full_box(b"mdhd", 0, 0, struct.pack(">IIIIHH", 0, 0, 1000, 1000, 0x55C4, 0))
        hdlr = _full_box(b"hdlr", 0, 0, b"\x00" * 4 + b"vide" + b"\x00" * 12 + b"VideoHandler\x00")
        mdia = _box(b"mdia", mdhd + hdlr + minf)
        identity_matrix = struct.pack(">9I", 0x00010000, 0, 0, 0, 0x00010000, 0, 0, 0, 0x40000000)
        tkhd = _full_box(
            b"tkhd",
            0,
            3,
            struct.pack(">IIIIIIHH", 0, 0, 1, 0, 1000, 0, 0, 0)
            + struct.pack(">HH", 0, 0)
            + identity_matrix
            + struct.pack(">II", 32 << 16, 32 << 16),
        )
        trak = _box(b"trak", tkhd + mdia)
        mvhd = _full_box(
            b"mvhd",
            0,
            0,
            struct.pack(">IIIIII", 0, 0, 1000, 1000, 0x00010000, 0x0100)
            + b"\x00" * 10
            + identity_matrix
            + b"\x00" * 24
            + struct.pack(">I", 2),
        )
        moov = _box(b"moov", mvhd + trak)
        return ftyp + moov + mdat

    probe = _assemble(0)
    mdat_offset = len(probe) - len(mdat) + 8
    return _assemble(mdat_offset)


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
        data = _make_unique_jpeg(idx)
        p.write_bytes(data)
        shas_3.add(sha256_bytes(data))

    album11_dir = sandbox.workdir / "album11"
    album11_dir.mkdir(parents=True, exist_ok=True)
    shas_11: set[str] = set()
    for idx in range(11):
        p = album11_dir / f"img_{idx:02d}.jpg"
        data = _make_unique_jpeg(100 + idx)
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


def test_f20_t1_thumb_sidecar_pairing_and_mp4_metadata(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`<stem>.thumb` sidecars pair with main MP4 without being sent as standalone messages."""
    media_dir: Path = sandbox.workdir / "video_pkg"
    media_dir.mkdir(parents=True, exist_ok=True)
    mp4_bytes = _build_minimal_h264_mp4()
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
        assert cluster.state.sent_media[0]["rpc"] == "messages.sendMedia"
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
        assert "report.txt" in cluster.state.sent_media[0]["caption"]
        assert len(cluster.state.uploaded_parts) == 1
        fid = next(iter(cluster.state.uploaded_parts))
        assert sha256_bytes(reassemble_uploaded_parts(cluster, fid)) == expected_sha
        assert not note_path.exists()
