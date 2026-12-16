"""Feature F10 (Tier 2): Corrupt SQLite/WAL handling, missing/mismatched `.part`, repeated SIGKILL."""

from __future__ import annotations

import json
import signal
import sqlite3
import subprocess
import time
from contextlib import closing
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import write_corrupted_sqlite
from harness.mock_dc_client import MultiDcMockCluster
from helpers_cluster import (
    authenticated_cluster,
    bootstrap_authenticated_cluster,
    seed_file,
    sha256_file,
)
from helpers_state import (
    find_sqlite_dbs,
    inspect_sqlite_wal_and_integrity,
    interrupt_download_after_commit,
    tdln_db,
)

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def test_signal_during_shutdown_interrupts_a_busy_wal_checkpoint(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    with authenticated_cluster(runner) as (_cluster, env):
        db = tdln_db(sandbox)
        target = sandbox.workdir / "history.json"
        with closing(sqlite3.connect(db)) as reader:
            # Pin a read snapshot through shutdown. The command can export
            # and persist its peer cache, but the WAL cannot be truncated.
            reader.execute("BEGIN")
            reader.execute("SELECT COUNT(*) FROM sqlite_schema").fetchone()
            proc = runner.spawn(
                [
                    "chat",
                    "export",
                    "-c",
                    "testchannel",
                    "-T",
                    "last",
                    "-i",
                    "1",
                    "--all",
                    "-o",
                    str(target),
                    "--json-errors",
                ],
                env=env,
            )
            deadline = time.monotonic() + 10
            while not target.exists():
                assert proc.poll() is None and time.monotonic() < deadline
                time.sleep(0.01)
            with pytest.raises(subprocess.TimeoutExpired):
                proc.wait(timeout=0.15)
            res = runner.collect(proc, sig=signal.SIGTERM, timeout=2)
            res.assert_exit(143)
            assert json.loads(res.stderr.splitlines()[-1])["category"] == "signal"
            assert json.loads(target.read_text())["messages"][0]["id"] == 10
            reader.rollback()
            assert reader.execute("PRAGMA integrity_check").fetchone() == ("ok",)
        runner.run(["account", "ls", "--json"], env=env, check=True)


def test_f10_t2_corrupted_sqlite_db_detected_without_panic(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with authenticated_cluster(runner, pty=True) as (_cluster, env):
        dbs = find_sqlite_dbs(sandbox)
        assert dbs, "Expected SQLite DB to exist after login"
        for db in dbs:
            write_corrupted_sqlite(db)

        acct_res = runner.run(["account", "ls", "--json"])
        assert acct_res.returncode != 0
        assert "panicked at" not in (acct_res.stdout + acct_res.stderr).lower()

        dl_res = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "-d",
                str(sandbox.workdir / "out"),
            ],
            env=env,
        )
        assert dl_res.returncode != 0
        assert "panicked at" not in (dl_res.stdout + dl_res.stderr).lower()


def test_f10_t2_truncated_or_garbage_wal_file_recovery(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        bootstrap_authenticated_cluster(runner, cluster, pty=True)

    dbs = find_sqlite_dbs(sandbox)
    assert dbs
    for db in dbs:
        wal_path = Path(f"{db}-wal")
        wal_path.write_bytes(b"\xde\xad\xbe\xef" * 128)

    res = runner.run(["account", "ls", "--json"])
    combined = (res.stdout + res.stderr).lower()
    assert "panicked at" not in combined
    res.assert_ok()
    accounts = res.json()
    assert isinstance(accounts, list)
    assert any(row.get("namespace") == "default" for row in accounts)
    for db in dbs:
        assert inspect_sqlite_wal_and_integrity(db) == ("wal", "ok")


@pytest.mark.parametrize(
    "damage, file_id, seed",
    [("missing", 7203, 66), ("truncated", 7204, 77), ("header", 7206, 89)],
)
def test_f10_t2_continue_restarts_when_staging_is_damaged(
    runner: TdlRunner,
    sandbox: Sandbox,
    damage: str,
    file_id: int,
    seed: int,
) -> None:
    with authenticated_cluster(runner, pty=True) as (cluster, env):
        _, expected = seed_file(
            cluster,
            dc_id=1,
            file_id=file_id,
            file_name=f"{damage}_part.bin",
            size=2 * 1024 * 1024,
            seed=seed,
            msg_id=11,
        )
        out = sandbox.workdir / f"out_{damage}_part"
        out.mkdir()
        args = ["dl", "-u", "https://t.me/testchannel/11", "-t", "1", "-d", str(out)]
        committed = interrupt_download_after_commit(runner, cluster, args, env, out)
        assert 0 < committed < 2 * 1024 * 1024
        (part,) = list(out.rglob("*.part"))
        if damage == "missing":
            part.unlink()
        elif damage == "truncated":
            part.write_bytes(b"CORRUPTED_PART_HEADER")
        else:
            size = part.stat().st_size
            with part.open("r+b") as f:
                first = f.read(1)[0]
                f.seek(0)
                f.write(bytes([first ^ 1]))
            assert part.stat().st_size == size

        result = runner.run([*args, "--continue", "--json"], env=env, check=True).json()
        (item,) = result["completed"]
        assert item["resumed_bytes"] == 0
        (final,) = [p for p in out.rglob("*") if p.is_file()]
        assert final.suffix != ".part"
        assert sha256_file(final) == expected


def test_f10_t2_repeated_sigkill_cycles_preserve_db_integrity(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with authenticated_cluster(runner, pty=True) as (cluster, env):
        _, sha_expected = seed_file(
            cluster,
            dc_id=1,
            file_id=7205,
            file_name="multi_kill_4mb.bin",
            size=4 * 1024 * 1024,
            seed=88,
            msg_id=11,
        )
        out_dir = sandbox.workdir / "out_multi_kill"
        out_dir.mkdir(parents=True, exist_ok=True)

        args = [
            "dl",
            "-u",
            "https://t.me/testchannel/11",
            "-t",
            "1",
            "-d",
            str(out_dir),
        ]
        committed = interrupt_download_after_commit(runner, cluster, args, env, out_dir)
        resume = [*args, "--continue"]
        committed = interrupt_download_after_commit(
            runner, cluster, resume, env, out_dir, min_bytes=committed + 1
        )
        result = runner.run([*resume, "--json"], env=env, check=True).json()
        assert result["completed"][0]["resumed_bytes"] == committed
        assert not list(out_dir.rglob("*.part"))
        (final,) = [p for p in out_dir.rglob("*") if p.is_file()]
        assert sha256_file(final) == sha_expected
        dbs = find_sqlite_dbs(sandbox)
        assert dbs
        for db in dbs:
            assert inspect_sqlite_wal_and_integrity(db) == ("wal", "ok")
