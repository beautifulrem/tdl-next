from __future__ import annotations

import os
import re
import sqlite3
import time
from collections.abc import Mapping, Sequence
from pathlib import Path
from typing import TYPE_CHECKING

import zstandard as zstd

from harness.fixtures import (
    TdataAccount,
    write_tdata,
)
from harness.mock_dc_client import MockMessage, MultiDcMockCluster
from harness.pty_driver import PtySession
from helpers_cluster import seed_file
from helpers_media import part_files

if TYPE_CHECKING:
    from conftest import Sandbox

__all__ = [
    "assert_mode_secure",
    "assert_no_secrets_in_tree",
    "find_sqlite_dbs",
    "inspect_sqlite_wal_and_integrity",
    "login_via_code_pty",
    "seed_authenticated_env",
    "seed_mock_media",
    "wait_chunks_committed",
    "write_corrupted_tdata",
    "write_custom_zstd_backup",
    "write_zstd_bomb_backup_tdl",
]

_SQLITE_MAGIC = b"SQLite format 3\x00"


def assert_no_secrets_in_tree(root: Path, secrets: Sequence[str]) -> None:
    """Scan all regular files under `root` and fail if any secret appears in plaintext."""
    non_empty = [s for s in secrets if s]
    if not non_empty or not root.exists():
        return

    encoded_secrets = [(s, s.encode("utf-8")) for s in non_empty]
    for path in sorted(root.rglob("*")):
        if path.is_symlink() or not path.is_file():
            continue
        try:
            raw = path.read_bytes()
        except OSError:
            continue
        for secret_str, secret_bytes in encoded_secrets:
            if secret_bytes in raw:
                raise AssertionError(
                    f"Secret {secret_str!r} leaked in file {path}"
                )


def assert_mode_secure(
    path: Path,
    expected_file_mode: int = 0o600,
    expected_dir_mode: int | None = 0o700,
) -> None:
    """Assert POSIX permissions on a sensitive file (and optionally its directory)."""
    if not path.exists():
        raise AssertionError(f"Expected path to exist for permission check: {path}")
    if os.name != "posix":
        return

    mode = path.stat().st_mode & 0o777
    if path.is_dir():
        target_dir_mode = 0o700 if expected_dir_mode is None else expected_dir_mode
        if mode != target_dir_mode:
            raise AssertionError(
                f"Directory {path} has insecure mode {oct(mode)}, expected {oct(target_dir_mode)}"
            )
        return

    if mode != expected_file_mode:
        raise AssertionError(
            f"File {path} has insecure mode {oct(mode)}, expected {oct(expected_file_mode)}"
        )
    if expected_dir_mode is not None:
        parent_mode = path.parent.stat().st_mode & 0o777
        if parent_mode != expected_dir_mode:
            raise AssertionError(
                f"Parent directory {path.parent} has insecure mode {oct(parent_mode)}, "
                f"expected {oct(expected_dir_mode)}"
            )


def find_sqlite_dbs(sandbox: Sandbox) -> list[Path]:
    """Discover SQLite database files across all sandbox storage locations."""
    roots = (
        sandbox.home,
        sandbox.xdg_config,
        sandbox.xdg_data,
        sandbox.xdg_state,
        sandbox.xdg_cache,
    )
    seen: set[Path] = set()
    found: list[Path] = []
    for root in roots:
        if not root.exists():
            continue
        for path in root.rglob("*"):
            if path.is_symlink() or not path.is_file():
                continue
            if path.name.endswith(("-wal", "-shm", "-journal")):
                continue
            resolved = path.resolve()
            if resolved in seen:
                continue
            is_sqlite = path.suffix.lower() in {".db", ".sqlite", ".sqlite3"}
            if not is_sqlite:
                try:
                    with path.open("rb") as fh:
                        is_sqlite = fh.read(len(_SQLITE_MAGIC)) == _SQLITE_MAGIC
                except OSError:
                    is_sqlite = False
            if is_sqlite:
                seen.add(resolved)
                found.append(path)
    return sorted(found)


def inspect_sqlite_wal_and_integrity(db_path: Path) -> tuple[str, str]:
    """Open a SQLite DB read-only and return (journal_mode, integrity_check)."""
    uri = f"file:{db_path}?mode=ro"
    conn = sqlite3.connect(uri, uri=True, timeout=5.0)
    try:
        journal_row = conn.execute("PRAGMA journal_mode;").fetchone()
        integrity_row = conn.execute("PRAGMA integrity_check;").fetchone()
        journal_mode = str(journal_row[0]).lower() if journal_row else ""
        integrity = str(integrity_row[0]).lower() if integrity_row else ""
        return journal_mode, integrity
    finally:
        conn.close()


def _committed_bytes(sandbox: Sandbox, out_dir: Path) -> int:
    """Largest `chunk_bitmaps.completed_bytes` of a task staging its `.part` in `out_dir`."""
    out_root = out_dir.resolve()
    best = -1
    for db in find_sqlite_dbs(sandbox):
        conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True, timeout=1.0)
        try:
            rows = conn.execute(
                "SELECT t.staging_path, b.completed_bytes FROM chunk_bitmaps b "
                "JOIN tasks t ON t.id = b.task_id"
            ).fetchall()
        except sqlite3.OperationalError:
            continue
        finally:
            conn.close()
        for staging_path, completed in rows:
            if staging_path and Path(staging_path).resolve().is_relative_to(out_root):
                best = max(best, int(completed))
    return best


def wait_chunks_committed(
    sandbox: Sandbox,
    out_dir: Path,
    *,
    min_bytes: int = 1,
    timeout: float = 10.0,
) -> int:
    """Wait until a download into `out_dir` has `min_bytes` durably recorded, then return the count.

    tdln flushes chunk bitmaps to SQLite in batches, so a chunk the mock has served
    survives SIGKILL only once its `chunk_bitmaps` row says so. `min_bytes=0` waits
    for the task row and its `.part` file alone. Raises `TimeoutError` otherwise.
    """
    deadline = time.monotonic() + timeout
    while True:
        committed = _committed_bytes(sandbox, out_dir)
        if committed >= min_bytes and part_files(out_dir):
            return committed
        if time.monotonic() >= deadline:
            raise TimeoutError(
                f"Timed out after {timeout}s waiting for >= {min_bytes} committed bytes in "
                f"{out_dir}: committed={committed}, part files={part_files(out_dir)}"
            )
        time.sleep(0.02)


def write_corrupted_tdata(root_dir: Path, mode: str) -> Path:
    """Create a corrupted Telegram Desktop `tdata` directory for negative testing.

    Supported `mode` values:
    - ``bad_magic``: overwrites ``TDF$`` header magic in ``key_datas``.
    - ``bad_checksum``: corrupts trailing MD5 checksum in ``key_datas``.
    - ``missing_key_data``: deletes ``key_datas`` while keeping encrypted account data.
    - ``truncated``: truncates ``key_datas`` mid-header/payload.
    """
    valid_modes = {"bad_magic", "bad_checksum", "missing_key_data", "truncated"}
    if mode not in valid_modes:
        raise ValueError(f"Unsupported corruption mode {mode!r}; expected one of {sorted(valid_modes)}")

    write_tdata(
        root_dir,
        accounts=[TdataAccount(user_id=123456, main_dc=2)],
        passcode=b"",
        suffix="s",
    )
    key_data_path = root_dir / "key_datas"
    raw = bytearray(key_data_path.read_bytes())

    if mode == "bad_magic":
        raw[:4] = b"BAD!"
        key_data_path.write_bytes(bytes(raw))
    elif mode == "bad_checksum":
        raw[-1] ^= 0xFF
        key_data_path.write_bytes(bytes(raw))
    elif mode == "missing_key_data":
        key_data_path.unlink()
    elif mode == "truncated":
        key_data_path.write_bytes(bytes(raw[:12]))

    return root_dir


def write_custom_zstd_backup(path: Path, payload: bytes) -> Path:
    """Compress arbitrary raw bytes into a `.backup.tdln` zstd archive."""
    path.parent.mkdir(parents=True, exist_ok=True)
    cctx = zstd.ZstdCompressor(level=3)
    path.write_bytes(cctx.compress(payload))
    return path


def write_zstd_bomb_backup_tdl(
    path: Path,
    *,
    uncompressed_bytes: int = 128 * 1024 * 1024,
) -> Path:
    """Write a small zstd-compressed `.backup.tdln` expanding to `uncompressed_bytes`."""
    if uncompressed_bytes < 64:
        raise ValueError("uncompressed_bytes must be >= 64")
    path.parent.mkdir(parents=True, exist_ok=True)
    prefix = b'{"default":{"bomb":"'
    suffix = b'"}}'
    body_len = uncompressed_bytes - len(prefix) - len(suffix)
    chunk = b"A" * min(1024 * 1024, body_len)

    cctx = zstd.ZstdCompressor(level=3)
    with path.open("wb") as fh, cctx.stream_writer(fh, closefd=False) as writer:
        writer.write(prefix)
        remaining = body_len
        while remaining > 0:
            piece = chunk if remaining >= len(chunk) else b"A" * remaining
            writer.write(piece)
            remaining -= len(piece)
        writer.write(suffix)
    return path


def seed_mock_media(
    cluster: MultiDcMockCluster,
    *,
    file_id: int,
    file_name: str,
    size: int,
    seed: int = 0,
    chat_id: int = 2001,
    msg_id: int = 11,
    date: int = 1700000100,
    text: str = "",
    dc_id: int = 1,
    mime_type: str = "application/octet-stream",
) -> tuple[MockMessage, bytes, str]:
    """Seed deterministic media bytes into `cluster` and return `(msg, data, sha256_hex)`."""
    mock_file, sha256_hex = seed_file(
        cluster,
        file_id=file_id,
        dc_id=dc_id,
        size=size,
        seed=seed,
        file_name=file_name,
        mime_type=mime_type,
        chat_id=chat_id,
        msg_id=msg_id,
        date=date,
        text=text,
    )
    msg = cluster.state.messages[chat_id][-1]
    return msg, mock_file.data, sha256_hex


def login_via_code_pty(
    tdl_bin: Path,
    sandbox: Sandbox,
    cluster: MultiDcMockCluster,
    *,
    phone: str = "+8613858528382",
    code: str = "12345",
    password: str | None = None,
    ns: str | None = None,
    extra_args: Sequence[str] = (),
    extra_env: Mapping[str, str] | None = None,
    timeout: float = 15.0,
) -> tuple[int, str]:
    """Execute interactive phone-code login over a real PTY and return `(rc, output)`."""
    argv: list[str] = [str(tdl_bin)]
    if ns is not None:
        argv.extend(["-n", ns])
    has_login_type = any(arg in ("--code", "-T", "--type") for arg in extra_args)
    if has_login_type:
        argv.extend(["login", *extra_args])
    else:
        argv.extend(["login", "-T", "code", *extra_args])

    merged_extra: dict[str, str] = cluster.dc_map_env()
    if extra_env:
        merged_extra.update(extra_env)
    env = sandbox.env(merged_extra)

    with PtySession(argv, env=env, cwd=sandbox.workdir, cols=100, rows=30) as pty_sess:
        pty_sess.read_until(re.compile(r"phone", re.IGNORECASE), timeout=timeout)
        pty_sess.drain(idle_ms=50.0, max_s=0.3)
        pty_sess.send(f"{phone}\r")

        pty_sess.read_until(re.compile(r"code", re.IGNORECASE), timeout=timeout)
        pty_sess.drain(idle_ms=50.0, max_s=0.3)
        pty_sess.send(f"{code}\r")

        if password is not None:
            pty_sess.read_until(
                re.compile(r"(password|2fa)", re.IGNORECASE), timeout=timeout
            )
            pty_sess.drain(idle_ms=50.0, max_s=0.3)
            pty_sess.send(f"{password}\r")

        rc = pty_sess.wait(timeout=timeout)
        output = pty_sess.raw_output.decode("utf-8", errors="replace")
    return rc, output


def seed_authenticated_env(
    cluster: MultiDcMockCluster,
    sandbox: Sandbox,
    tdl_bin: Path,
    *,
    ns: str | None = None,
    phone: str = "+8613858528382",
    code: str = "12345",
    password: str | None = None,
) -> dict[str, str]:
    """Authenticate `sandbox` against `cluster` via phone login and return `dc_map_env()`."""
    rc, output = login_via_code_pty(
        tdl_bin,
        sandbox,
        cluster,
        phone=phone,
        code=code,
        password=password,
        ns=ns,
    )
    if rc != 0:
        raise AssertionError(
            f"seed_authenticated_env failed with exit code {rc}.\nOutput:\n{output}"
        )
    return cluster.dc_map_env()
