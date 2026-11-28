from __future__ import annotations

import base64
import hashlib
import json
import os
import secrets
import struct
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

import zstandard as zstd
from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes

_BLK_STRUCT = struct.Struct("<QQ")


def aes_ige_encrypt(plaintext: bytes, key: bytes, iv: bytes) -> bytes:
    if len(key) != 32 or len(iv) != 32:
        raise ValueError("AES-256-IGE requires 32-byte key and 32-byte iv")
    if len(plaintext) % 16 != 0:
        raise ValueError("AES-IGE plaintext length must be multiple of 16")
    ecb = Cipher(algorithms.AES(key), modes.ECB()).encryptor()
    blk = _BLK_STRUCT
    unpack_from = blk.unpack_from
    unpack = blk.unpack
    pack = blk.pack
    pack_into = blk.pack_into
    update = ecb.update
    c0, c1 = unpack_from(iv, 0)
    m0, m1 = unpack_from(iv, 16)
    out = bytearray(len(plaintext))
    for i in range(0, len(plaintext), 16):
        mi0, mi1 = unpack_from(plaintext, i)
        e0, e1 = unpack(update(pack(mi0 ^ c0, mi1 ^ c1)))
        ci0, ci1 = e0 ^ m0, e1 ^ m1
        pack_into(out, i, ci0, ci1)
        c0, c1 = ci0, ci1
        m0, m1 = mi0, mi1
    ecb.finalize()
    return bytes(out)


def aes_ige_decrypt(ciphertext: bytes, key: bytes, iv: bytes) -> bytes:
    if len(key) != 32 or len(iv) != 32:
        raise ValueError("AES-256-IGE requires 32-byte key and 32-byte iv")
    if len(ciphertext) % 16 != 0:
        raise ValueError("AES-IGE ciphertext length must be multiple of 16")
    ecb = Cipher(algorithms.AES(key), modes.ECB()).decryptor()
    blk = _BLK_STRUCT
    unpack_from = blk.unpack_from
    unpack = blk.unpack
    pack = blk.pack
    pack_into = blk.pack_into
    update = ecb.update
    c0, c1 = unpack_from(iv, 0)
    m0, m1 = unpack_from(iv, 16)
    out = bytearray(len(ciphertext))
    for i in range(0, len(ciphertext), 16):
        ci0, ci1 = unpack_from(ciphertext, i)
        d0, d1 = unpack(update(pack(ci0 ^ m0, ci1 ^ m1)))
        mi0, mi1 = d0 ^ c0, d1 ^ c1
        pack_into(out, i, mi0, mi1)
        c0, c1 = ci0, ci1
        m0, m1 = mi0, mi1
    ecb.finalize()
    return bytes(out)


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


def _encode_kv_meta(meta: Mapping[str, Mapping[str, bytes]]) -> bytes:
    serializable: dict[str, dict[str, str]] = {}
    for ns, entries in meta.items():
        serializable[ns] = {
            k: base64.b64encode(v).decode("ascii") for k, v in entries.items()
        }
    return json.dumps(serializable, separators=(",", ":")).encode("utf-8")


def write_backup_tdl(
    path: Path,
    meta: Mapping[str, Mapping[str, bytes]] | bytes,
) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    raw_json = meta if isinstance(meta, (bytes, bytearray)) else _encode_kv_meta(meta)
    cctx = zstd.ZstdCompressor(level=3)
    path.write_bytes(cctx.compress(bytes(raw_json)))
    return path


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
