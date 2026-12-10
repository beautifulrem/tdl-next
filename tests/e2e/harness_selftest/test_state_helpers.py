from __future__ import annotations

import sqlite3
from pathlib import Path

import pytest

from conftest import Sandbox
from helpers_state import inspect_sqlite_wal_and_integrity, wait_chunks_committed

pytestmark = pytest.mark.selftest


def test_sqlite_helpers_handle_uri_metacharacters(tmp_path: Path) -> None:
    sandbox = Sandbox.create(tmp_path / "weird?# dir")
    db_path = sandbox.xdg_data / "state?#.db"
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir()
    staging_path = out_dir / "download.part"
    staging_path.write_bytes(b"data")
    conn = sqlite3.connect(db_path)
    try:
        conn.executescript(
            "PRAGMA journal_mode=WAL;"
            "CREATE TABLE tasks (id INTEGER PRIMARY KEY, state TEXT, staging_path TEXT);"
            "CREATE TABLE chunk_bitmaps (task_id INTEGER, completed_bytes INTEGER);"
        )
        conn.execute("INSERT INTO tasks VALUES (1, 'running', ?)", (str(staging_path),))
        conn.execute("INSERT INTO chunk_bitmaps VALUES (1, 4)")
        conn.commit()
    finally:
        conn.close()

    assert inspect_sqlite_wal_and_integrity(db_path) == ("wal", "ok")
    assert wait_chunks_committed(sandbox, out_dir, min_bytes=4) == 4
