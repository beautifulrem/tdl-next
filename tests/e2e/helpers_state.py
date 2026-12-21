from __future__ import annotations

import json
import os
import signal
import sqlite3
import time
from collections.abc import Sequence
from pathlib import Path
from typing import TYPE_CHECKING

import zstandard as zstd

from harness.fixtures import (
    TdataAccount,
    write_tdata,
)
from harness.mock_dc_client import MultiDcMockCluster
from helpers_media import part_files

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

__all__ = [
    "assert_healthy_databases",
    "assert_mode_secure",
    "assert_no_secrets_in_tree",
    "assert_storage_modes",
    "backup_namespaces",
    "find_sqlite_dbs",
    "inspect_sqlite_wal_and_integrity",
    "interrupt_download_after_commit",
    "storage_files",
    "tdln_db",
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
                raise AssertionError(f"Secret {secret_str!r} leaked in file {path}")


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


def storage_files(sandbox: Sandbox) -> list[Path]:
    roots = (
        sandbox.xdg_data,
        sandbox.xdg_config,
        sandbox.xdg_state,
        sandbox.home / ".tdl-next",
    )
    return sorted(
        {
            path
            for root in roots
            for path in root.rglob("*")
            if not path.is_symlink() and path.is_file()
        }
    )


def assert_storage_modes(sandbox: Sandbox) -> None:
    dbs = find_sqlite_dbs(sandbox)
    assert dbs, "Expected a database after login"
    for path in sorted(set(dbs).union(storage_files(sandbox))):
        assert_mode_secure(path)


def assert_healthy_databases(sandbox: Sandbox) -> None:
    dbs = find_sqlite_dbs(sandbox)
    assert dbs, "Expected a database in the test sandbox"
    for db in dbs:
        assert_mode_secure(db)
        assert inspect_sqlite_wal_and_integrity(db) == ("wal", "ok"), db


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


def tdln_db(sandbox: Sandbox) -> Path:
    """Require exactly one application database in the sandbox."""
    (db,) = [p for p in find_sqlite_dbs(sandbox) if p.name == "tdln.sqlite"]
    return db


def _sqlite_read_only_uri(db_path: Path) -> str:
    return f"{db_path.resolve().as_uri()}?mode=ro"


def inspect_sqlite_wal_and_integrity(db_path: Path) -> tuple[str, str]:
    """Open a SQLite DB read-only and return (journal_mode, integrity_check)."""
    uri = _sqlite_read_only_uri(db_path)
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
    """Largest `chunk_bitmaps.completed_bytes` of a non-terminal task with a live `.part` in `out_dir`."""
    out_root = out_dir.resolve()
    best = -1
    for db in find_sqlite_dbs(sandbox):
        conn: sqlite3.Connection | None = None
        try:
            conn = sqlite3.connect(_sqlite_read_only_uri(db), uri=True, timeout=1.0)
            rows = conn.execute(
                "SELECT t.staging_path, b.completed_bytes FROM chunk_bitmaps b "
                "JOIN tasks t ON t.id = b.task_id "
                "WHERE t.state NOT IN ('completed', 'canceled')"
            ).fetchall()
        except sqlite3.OperationalError:
            continue
        finally:
            if conn is not None:
                conn.close()
        for staging_path, completed in rows:
            if not staging_path:
                continue
            p = Path(staging_path.removeprefix("\x00tdln-checked-v1:")).resolve()
            if p.is_relative_to(out_root) and p.is_file():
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


def interrupt_download_after_commit(
    runner: TdlRunner,
    cluster: MultiDcMockCluster,
    args: Sequence[str],
    env: dict[str, str],
    out_dir: Path,
    *,
    min_bytes: int = 1,
    rpc: str = "upload.getFile",
    dc_id: int | None = None,
    timeout: float = 10.0,
) -> int:
    """Let one read complete and block subsequent reads until the process is killed."""
    try:
        cluster.faults.inject_stall(rpc, stall_seconds=0, dc_id=dc_id)
        cluster.faults.inject_stall(rpc, stall_seconds=timeout, dc_id=dc_id, times=None)
        proc = runner.spawn(args, env=env)
        try:
            wait_chunks_committed(
                runner.sandbox, out_dir, min_bytes=min_bytes, timeout=timeout
            )
        finally:
            result = runner.collect(proc, signal.SIGKILL)
    finally:
        cluster.faults.clear()
    if os.name == "posix":
        result.assert_exit(-signal.SIGKILL)
    return wait_chunks_committed(runner.sandbox, out_dir, min_bytes=min_bytes)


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
        raise ValueError(
            f"Unsupported corruption mode {mode!r}; expected one of {sorted(valid_modes)}"
        )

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


def backup_namespaces(path: Path) -> dict[str, dict[str, object]]:
    """Read a small unencrypted archive produced by a test command."""
    data = json.loads(zstd.ZstdDecompressor().decompress(path.read_bytes()))
    assert isinstance(data, dict) and data["version"] == 1
    namespaces = data["namespaces"]
    assert isinstance(namespaces, dict)
    return namespaces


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
    prefix = b'{"version":1,"namespaces":{"default":{"app_kind":"builtin","home_dc":1,"first_name":"'
    suffix = b'"}}}'
    if uncompressed_bytes < len(prefix) + len(suffix) + 1:
        raise ValueError(
            f"uncompressed_bytes must be >= {len(prefix) + len(suffix) + 1}"
        )
    path.parent.mkdir(parents=True, exist_ok=True)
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
