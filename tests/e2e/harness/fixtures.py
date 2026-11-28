from __future__ import annotations

import base64
import hashlib
import json
import os
import secrets
import struct
import subprocess
import tempfile
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

import zstandard as zstd

from harness.mock_mtproto import aes_ige_encrypt


def make_deterministic_bytes(size: int, seed: int = 0) -> bytes:
    """Fast deterministic byte generator using SHA-256 counter blocks."""
    if size <= 0:
        return b""
    out = bytearray()
    counter = 0
    seed_bytes = seed.to_bytes(8, "little", signed=True)
    while len(out) < size:
        block = hashlib.sha256(seed_bytes + counter.to_bytes(8, "little")).digest()
        out.extend(block)
        counter += 1
    return bytes(out[:size])


def write_media_file(path: Path, size: int, seed: int = 0) -> tuple[Path, str]:
    path.parent.mkdir(parents=True, exist_ok=True)
    data = make_deterministic_bytes(size, seed=seed)
    path.write_bytes(data)
    digest = hashlib.sha256(data).hexdigest()
    return path, digest


def write_chat_export_json(
    path: Path,
    chat_id: int,
    messages: Sequence[Mapping[str, Any]],
    *,
    desktop_format: bool = False,
    chat_name: str = "Mock Chat",
) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    if desktop_format:
        payload: dict[str, Any] = {
            "name": chat_name,
            "type": "public_supergroup",
            "id": chat_id,
            "messages": list(messages),
        }
    else:
        payload = {
            "id": chat_id,
            "messages": list(messages),
        }
    path.write_text(json.dumps(payload, indent=2, ensure_ascii=False), encoding="utf-8")
    return path


def write_corrupted_file(path: Path, content: bytes = b"{corrupt_json_payload") -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(content)
    return path


def write_corrupted_sqlite(path: Path) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    # Valid SQLite magic header followed by garbage B-tree page
    path.write_bytes(b"SQLite format 3\x00" + b"\xff" * 4080)
    return path


def create_symlink_escape_fixture(
    base_dir: Path,
    *,
    secret_content: bytes = b"OUTSIDE_SECRET_DO_NOT_OVERWRITE",
    symlink_name: str = "escape_link",
) -> tuple[Path, Path]:
    base_dir.mkdir(parents=True, exist_ok=True)
    outside_dir = base_dir.parent / f"{base_dir.name}_outside"
    outside_dir.mkdir(parents=True, exist_ok=True)
    secret_file = outside_dir / "secret.txt"
    secret_file.write_bytes(secret_content)
    link_path = base_dir / symlink_name
    if link_path.exists() or link_path.is_symlink():
        link_path.unlink()
    os.symlink(outside_dir, link_path)
    return secret_file, link_path


def build_gotd_session_json(
    dc: int,
    addr: str,
    auth_key: bytes,
    *,
    test_mode: bool = False,
    dc_options: list[dict[str, Any]] | None = None,
    salt: int = 0,
) -> bytes:
    if len(auth_key) != 256:
        raise ValueError(f"gotd session AuthKey must be 256 bytes, got {len(auth_key)}")
    auth_key_id = hashlib.sha1(auth_key).digest()[12:20]
    host, _, port_s = addr.rpartition(":")
    port = int(port_s) if port_s else 443
    if dc_options is None:
        dc_options = [
            {
                "Flags": 0,
                "Ipv6": False,
                "MediaOnly": False,
                "TcpoOnly": False,
                "Cdn": False,
                "Static": False,
                "ThisPortOnly": False,
                "ID": dc,
                "IPAddress": host or "127.0.0.1",
                "Port": port,
                "Secret": None,
            }
        ]
    session_obj = {
        "Version": 1,
        "Data": {
            "Config": {
                "BlockedMode": False,
                "ForceTryIpv6": False,
                "Date": 1700000000,
                "Expires": 1700003600,
                "TestMode": test_mode,
                "ThisDC": dc,
                "DCOptions": dc_options,
                "DCTxtDomainName": "",
                "TmpSessions": 0,
                "WebfileDCID": dc,
            },
            "DC": dc,
            "Addr": addr,
            "AuthKey": base64.b64encode(auth_key).decode("ascii"),
            "AuthKeyID": base64.b64encode(auth_key_id).decode("ascii"),
            "Salt": salt,
        },
    }
    return json.dumps(session_obj, separators=(",", ":")).encode("utf-8")


def _encode_kv_meta(meta: Mapping[str, Mapping[str, bytes]]) -> bytes:
    serializable: dict[str, dict[str, str]] = {}
    for ns, entries in meta.items():
        serializable[ns] = {
            k: base64.b64encode(v).decode("ascii") for k, v in entries.items()
        }
    return json.dumps(serializable, separators=(",", ":")).encode("utf-8")


def write_file_kv(path: Path, meta: Mapping[str, Mapping[str, bytes]]) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(_encode_kv_meta(meta))
    os.chmod(path, 0o644)
    return path


def write_backup_tdl(path: Path, meta: Mapping[str, Mapping[str, bytes]]) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    raw_json = _encode_kv_meta(meta)
    cctx = zstd.ZstdCompressor(level=3)
    path.write_bytes(cctx.compress(raw_json))
    return path


def _fnv1a_64(data: bytes) -> int:
    h = 0xCBF29CE484222325
    for b in data:
        h ^= b
        h = (h * 0x0100000001B3) & 0xFFFFFFFFFFFFFFFF
    return h


def _write_bbolt_meta_page(
    buf: bytearray,
    offset: int,
    pgid: int,
    page_size: int,
    root_pgid: int,
    pgid_hwm: int,
    txid: int,
) -> None:
    # Page header: id(u64), flags=0x04(u16), count=0(u16), overflow=0(u32)
    struct.pack_into("<QHHI", buf, offset, pgid, 0x04, 0, 0)
    meta_body = bytearray(56)
    struct.pack_into(
        "<IIIIQQQQQ",
        meta_body,
        0,
        0xED0CDAED,  # magic
        2,  # version
        page_size,
        0,  # flags
        root_pgid,
        0,  # root sequence
        2,  # freelist pgid
        pgid_hwm,
        txid,
    )
    csum = _fnv1a_64(bytes(meta_body))
    buf[offset + 16 : offset + 72] = meta_body
    struct.pack_into("<Q", buf, offset + 72, csum)


def _encode_bbolt_leaf_span(
    pgid: int,
    items: list[tuple[int, bytes, bytes]],
    page_size: int = 4096,
) -> tuple[bytes, int]:
    table_end = 16 + 16 * len(items)
    payload_bytes = sum(len(k) + len(v) for _, k, v in items)
    total_needed = table_end + payload_bytes
    span_pages = max(1, (total_needed + page_size - 1) // page_size)
    span = bytearray(span_pages * page_size)
    struct.pack_into("<QHHI", span, 0, pgid, 0x02, len(items), span_pages - 1)
    cursor = table_end
    for idx, (flags, k, v) in enumerate(items):
        elem_off = 16 + idx * 16
        pos = cursor - elem_off
        struct.pack_into("<IIII", span, elem_off, flags, pos, len(k), len(v))
        span[cursor : cursor + len(k)] = k
        cursor += len(k)
        span[cursor : cursor + len(v)] = v
        cursor += len(v)
    return bytes(span), span_pages


def build_bbolt_v2(buckets: Mapping[str, Mapping[str, bytes]]) -> bytes:
    """Build a valid `go.etcd.io/bbolt` v2 database file in pure Python."""
    page_size = 4096
    sorted_buckets = sorted(buckets.items(), key=lambda kv: kv[0].encode("utf-8"))
    root_table_end = 16 + 16 * len(sorted_buckets)
    root_payload = sum(len(name.encode("utf-8")) + 16 for name, _ in sorted_buckets)
    root_span_pages = max(1, (root_table_end + root_payload + page_size - 1) // page_size)

    next_pgid = 3 + root_span_pages
    sub_spans: list[bytes] = []
    root_items: list[tuple[int, bytes, bytes]] = []
    for bucket_name, entries in sorted_buckets:
        sorted_kv = sorted(
            ((0, k.encode("utf-8"), bytes(v)) for k, v in entries.items()),
            key=lambda item: item[1],
        )
        sub_pgid = next_pgid
        sub_bytes, sub_pages = _encode_bbolt_leaf_span(sub_pgid, sorted_kv, page_size)
        sub_spans.append(sub_bytes)
        next_pgid += sub_pages
        bucket_header = struct.pack("<QQ", sub_pgid, len(sorted_kv))
        root_items.append((0x01, bucket_name.encode("utf-8"), bucket_header))

    root_bytes, _ = _encode_bbolt_leaf_span(3, root_items, page_size)
    total_pages = next_pgid
    db = bytearray(3 * page_size)
    _write_bbolt_meta_page(db, 0, 0, page_size, 3, total_pages, 1)
    _write_bbolt_meta_page(db, page_size, 1, page_size, 3, total_pages, 2)
    # Page 2 is zeroed freelist
    return bytes(db) + root_bytes + b"".join(sub_spans)


def write_bolt_kv(
    dir_path: Path,
    meta: Mapping[str, Mapping[str, bytes]],
    go_bin: Path | None = None,
) -> Path:
    del go_bin
    dir_path.mkdir(parents=True, exist_ok=True)
    for ns, entries in meta.items():
        (dir_path / ns).write_bytes(build_bbolt_v2({ns: entries}))
    return dir_path


def write_legacy_kv(
    db_path: Path,
    meta: Mapping[str, Mapping[str, bytes]],
    go_bin: Path | None = None,
) -> Path:
    del go_bin
    db_path.parent.mkdir(parents=True, exist_ok=True)
    db_path.write_bytes(build_bbolt_v2(meta))
    return db_path


# Telegram Desktop tdata builder (verified against gotd/td/session/tdesktop)

@dataclass
class TdataAccount:
    user_id: int
    main_dc: int = 2
    dc_keys: dict[int, bytes] = field(default_factory=dict)

    def __post_init__(self) -> None:
        if not self.dc_keys:
            self.dc_keys = {self.main_dc: secrets.token_bytes(256)}


def tdesktop_file_key(name: str) -> str:
    digest = hashlib.md5(name.encode("utf-8")).digest()
    swapped = bytes(((b << 4) | (b >> 4)) & 0xFF for b in digest)
    return swapped.hex().upper()[:16]


def _qbytearray_be(data: bytes) -> bytes:
    return struct.pack(">I", len(data)) + data


def _qbytearray_le(data: bytes) -> bytes:
    return struct.pack("<I", len(data)) + data


def _tdesktop_create_local_key(passcode: bytes, salt: bytes) -> bytes:
    iters = 1 if len(passcode) == 0 else 100_000
    h = hashlib.sha512(salt + passcode + salt).digest()
    return hashlib.pbkdf2_hmac("sha512", h, salt, iters, dklen=256)


def _tdesktop_old_keys(key256: bytes, msg_key: bytes) -> tuple[bytes, bytes]:
    # crypto.OldKeys(key256, msg_key, crypto.Server -> x=8)
    x = 8
    sha1_a = hashlib.sha1(msg_key + key256[x : x + 32]).digest()
    sha1_b = hashlib.sha1(
        key256[x + 32 : x + 48] + msg_key + key256[x + 48 : x + 64]
    ).digest()
    sha1_c = hashlib.sha1(key256[x + 64 : x + 96] + msg_key).digest()
    sha1_d = hashlib.sha1(msg_key + key256[x + 96 : x + 128]).digest()
    aes_key = sha1_a[0:8] + sha1_b[8:20] + sha1_c[4:16]
    aes_iv = sha1_a[8:20] + sha1_b[0:8] + sha1_c[16:20] + sha1_d[0:8]
    return aes_key, aes_iv


def _tdesktop_encrypt_local(plaintext: bytes, local_key: bytes) -> bytes:
    if len(plaintext) % 16 != 0:
        raise ValueError("encryptLocal input must be padded to 16 bytes")
    msg_key = hashlib.sha1(plaintext).digest()[:16]
    aes_key, aes_iv = _tdesktop_old_keys(local_key, msg_key)
    return msg_key + aes_ige_encrypt(plaintext, aes_key, aes_iv)


def _pad16_with_len_prefix(body: bytes) -> bytes:
    total = 4 + len(body)
    pad = (16 - (total % 16)) % 16
    full_len = total + pad
    return struct.pack("<I", full_len) + body + (b"\x00" * pad)


def _write_tdf_file(path: Path, payload: bytes, version: int = 0x04010000) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    magic = b"TDF$"
    footer_input = payload + struct.pack("<II", len(payload), version) + magic
    checksum = hashlib.md5(footer_input).digest()
    path.write_bytes(magic + struct.pack("<I", version) + payload + checksum)
    return path


def write_tdata(
    root_dir: Path,
    *,
    accounts: Sequence[TdataAccount],
    passcode: bytes = b"",
    suffix: str = "s",
) -> Path:
    if not accounts:
        raise ValueError("At least one TdataAccount is required")
    if suffix not in ("0", "1", "s"):
        raise ValueError(f"Invalid tdata suffix {suffix!r}")

    root_dir.mkdir(parents=True, exist_ok=True)
    salt = secrets.token_bytes(32)
    passcode_key = _tdesktop_create_local_key(passcode, salt)
    local_key = secrets.token_bytes(256)

    # key_data inner: writeArray_le(localKey_256B) padded to 16B (4 + 256 + 12 = 272)
    key_inner = _qbytearray_le(local_key) + (b"\x00" * 12)
    key_encrypted = _tdesktop_encrypt_local(key_inner, passcode_key)

    account_indices = list(range(len(accounts)))
    info_body = struct.pack(">I", len(account_indices)) + b"".join(
        struct.pack(">I", idx) for idx in account_indices
    )
    info_inner = _pad16_with_len_prefix(info_body)
    info_encrypted = _tdesktop_encrypt_local(info_inner, local_key)

    key_data_payload = (
        _qbytearray_be(salt)
        + _qbytearray_be(key_encrypted)
        + _qbytearray_be(info_encrypted)
    )
    _write_tdf_file(root_dir / f"key_data{suffix}", key_data_payload)

    for idx, acc in enumerate(accounts):
        key_name = "data" if idx == 0 else f"data#{idx + 1}"
        file_key = tdesktop_file_key(key_name)

        # dbiMtpAuthorization = 0x4b
        auth_items = b"".join(
            struct.pack(">I", dc_id) + auth_k
            for dc_id, auth_k in sorted(acc.dc_keys.items())
        )
        # mainLength (uint32_be) + kWideIdsTag + userID + mainDC + len(keys) + keys
        main_body = (
            struct.pack(">Q", 0xFFFFFFFFFFFFFFFF)
            + struct.pack(">Q", acc.user_id)
            + struct.pack(">I", acc.main_dc)
            + struct.pack(">I", len(acc.dc_keys))
            + auth_items
        )
        mtp_body = (
            struct.pack(">II", 0x4B, len(main_body))
            + main_body
        )
        mtp_inner = _pad16_with_len_prefix(mtp_body)
        mtp_encrypted = _tdesktop_encrypt_local(mtp_inner, local_key)
        _write_tdf_file(root_dir / f"{file_key}{suffix}", _qbytearray_be(mtp_encrypted))

    return root_dir
