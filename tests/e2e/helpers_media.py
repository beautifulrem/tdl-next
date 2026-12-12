from __future__ import annotations

import struct
from pathlib import Path
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from harness.pty_driver import PtySession

__all__ = [
    "assert_tui_clean_exit",
    "make_minimal_h264_mp4",
    "make_minimal_jpeg",
    "non_part_files",
    "part_files",
]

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


def make_minimal_jpeg(tag: int = 1) -> bytes:
    """Return a valid baseline JPEG containing a unique COM (0xFFFE) marker for `tag`."""
    comment = f"tdl-e2e-photo-{tag:04d}".encode("ascii")
    com_seg = b"\xff\xfe" + struct.pack(">H", len(comment) + 2) + comment
    return _MINIMAL_JPEG[:-2] + com_seg + _MINIMAL_JPEG[-2:]


def _box(tag: bytes, payload: bytes) -> bytes:
    return struct.pack(">I", 8 + len(payload)) + tag + payload


def _full_box(tag: bytes, version: int, flags: int, payload: bytes) -> bytes:
    header = struct.pack(">I", ((version & 0xFF) << 24) | (flags & 0xFFFFFF))
    return _box(tag, header + payload)


def make_minimal_h264_mp4() -> bytes:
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

    def _assemble(chunk_offset: int) -> bytes:
        stco = _full_box(b"stco", 0, 0, struct.pack(">II", 1, chunk_offset))
        stbl = _box(b"stbl", stsd + stts + stsc + stsz + stco)
        url_box = _full_box(b"url ", 0, 1, b"")
        dref = _full_box(b"dref", 0, 0, struct.pack(">I", 1) + url_box)
        dinf = _box(b"dinf", dref)
        vmhd = _full_box(b"vmhd", 0, 1, b"\x00" * 8)
        minf = _box(b"minf", vmhd + dinf + stbl)
        mdhd = _full_box(
            b"mdhd", 0, 0, struct.pack(">IIIIHH", 0, 0, 1000, 1000, 0x55C4, 0)
        )
        hdlr = _full_box(
            b"hdlr", 0, 0, b"\x00" * 4 + b"vide" + b"\x00" * 12 + b"VideoHandler\x00"
        )
        mdia = _box(b"mdia", mdhd + hdlr + minf)
        identity_matrix = struct.pack(
            ">9I", 0x00010000, 0, 0, 0, 0x00010000, 0, 0, 0, 0x40000000
        )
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


def non_part_files(directory: Path, *, recursive: bool = True) -> list[Path]:
    """Return sorted regular finalized files under `directory` (excluding `.part`/`.tmp`)."""
    if not directory.exists():
        return []
    it = directory.rglob("*") if recursive else directory.iterdir()
    return sorted(
        p for p in it if p.is_file() and not p.name.endswith((".part", ".tmp"))
    )


def part_files(directory: Path, *, recursive: bool = True) -> list[Path]:
    """Return sorted `.part`/`.tmp` staging files under `directory`."""
    if not directory.exists():
        return []
    it = directory.rglob("*") if recursive else directory.iterdir()
    return sorted(p for p in it if p.is_file() and p.name.endswith((".part", ".tmp")))


def assert_tui_clean_exit(
    pty_sess: PtySession,
    *,
    key: str = "q",
    timeout: float = 5.0,
) -> None:
    """Send quit key to an active TUI PTY session and assert clean alt-screen/cursor/termios restore."""
    pty_sess.send_key(key)
    rc = pty_sess.wait(timeout=timeout)
    assert rc == 0, f"Expected TUI exit code 0, got {rc}"
    assert pty_sess.screen.exited_alt_screen_cleanly is True
    assert pty_sess.screen.showed_cursor_cleanly is True
    assert pty_sess.slave_termios_is_canonical_echo() is True
