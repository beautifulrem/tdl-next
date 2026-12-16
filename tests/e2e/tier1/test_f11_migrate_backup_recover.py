"""Feature F11 (Tier 1): Native `tdl backup` and `tdl recover` roundtrip."""

from __future__ import annotations

import re
import sqlite3
from contextlib import closing
from pathlib import Path

import pytest

from conftest import Sandbox
from harness.cli import TdlRunner
from harness.mock_dc_client import MockUser, MultiDcMockCluster
from helpers_cluster import (
    authenticated_cluster,
    bootstrap_authenticated_cluster,
    seed_file,
    sha256_file,
)
from helpers_state import (
    assert_mode_secure,
    backup_namespaces,
    find_sqlite_dbs,
    tdln_db,
)

pytestmark = pytest.mark.tier1


def test_f11_t1_backup_creates_valid_archive_at_custom_dst(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        bootstrap_authenticated_cluster(runner, cluster)

        out_path = sandbox.workdir / "exports" / "custom.backup.tdln"
        out_path.parent.mkdir(parents=True, exist_ok=True)
        runner.run(["backup", "-d", str(out_path)], env=sandbox.env()).assert_ok()

    assert out_path.is_file()
    assert_mode_secure(out_path, expected_file_mode=0o600, expected_dir_mode=None)

    assert set(backup_namespaces(out_path)) == {"default"}


def test_f11_t1_backup_default_filename_in_workdir(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        bootstrap_authenticated_cluster(runner, cluster)

        runner.run(["backup"], env=sandbox.env()).assert_ok()

    backups = list(sandbox.workdir.glob("*.backup.tdln"))
    assert len(backups) == 1, f"Expected 1 default backup file, found {backups}"
    assert re.match(
        r"^\d{4}-\d{2}-\d{2}-\d{2}_\d{2}_\d{2}\.backup\.tdln$", backups[0].name
    )
    assert set(backup_namespaces(backups[0])) == {"default"}


@pytest.mark.parametrize("use_directory", [False, True])
def test_concurrent_automatic_backups_get_distinct_names(
    runner: TdlRunner, sandbox: Sandbox, use_directory: bool
) -> None:
    with authenticated_cluster(runner) as (_cluster, env):
        out = sandbox.workdir / "backups" if use_directory else sandbox.workdir
        out.mkdir(exist_ok=True)
        args = ["backup", "--json"]
        if use_directory:
            args.extend(["-d", str(out)])
        jobs = [runner.spawn(args, env=env) for _ in range(4)]
        outputs = set()
        for proc in jobs:
            path = Path(
                runner.collect(proc, timeout=25).assert_ok().json()["output_path"]
            )
            assert path.parent.resolve() == out.resolve()
            assert path.name.endswith(".backup.tdln")
            assert set(backup_namespaces(path)) == {"default"}
            outputs.add(path)
        assert len(outputs) == len(jobs)

        explicit = out / "named.backup.tdln"
        explicit.write_bytes(b"replace me")
        runner.run(["backup", "-d", str(explicit)], env=env, check=True)
        assert set(backup_namespaces(explicit)) == {"default"}


def test_recover_replaces_an_unreadable_session(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    with authenticated_cluster(runner) as (_cluster, env):
        archive = sandbox.workdir / "before.backup.tdln"
        runner.run(["backup", "-d", str(archive)], env=env, check=True)
        database = tdln_db(sandbox)
        with closing(sqlite3.connect(database)) as db:
            db.execute(
                "INSERT INTO dc_endpoints (namespace, dc_id, ipv4, ipv6, updated_at_ms) "
                "SELECT namespace, 0, '0.0.0.0:0', '[::]:0', 42 FROM namespaces"
            )
            db.commit()
            assert db.execute("SELECT 1 FROM dc_endpoints WHERE dc_id=0").fetchone()
            runner.run(["recover", "-f", str(archive)], env=env, check=True)
            assert not db.execute("SELECT 1 FROM dc_endpoints WHERE dc_id=0").fetchone()
        runner.run(["chat", "ls", "--json"], env=env, check=True)


def test_recover_replaces_the_owner_of_an_existing_namespace(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        _, expected = seed_file(cluster, file_id=12001, size=4096, seed=94, msg_id=11)
        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(sandbox.workdir / "out")],
            env=env,
            check=True,
        )
        own = sandbox.workdir / "own.backup.tdln"
        runner.run(["backup", "-d", str(own)], env=env, check=True)
        runner.run(["recover", "-f", str(own)], env=env, check=True)
        with closing(sqlite3.connect(tdln_db(sandbox))) as db:
            assert db.execute("SELECT state FROM tasks").fetchall() == [("completed",)]
            assert db.execute("SELECT 1 FROM transfer_history").fetchall() == [(1,)]

        other = Sandbox.create(sandbox.root / "other")
        second = TdlRunner(runner.bin_path, other)
        cluster.state.self_user = MockUser(id=2002, username="other", access_hash=321)
        other_env = bootstrap_authenticated_cluster(second, cluster)
        archive = other.workdir / "other.backup.tdln"
        second.run(["backup", "-d", str(archive)], env=other_env, check=True)
        runner.run(["recover", "-f", str(archive)], env=env, check=True)
        with closing(sqlite3.connect(tdln_db(sandbox))) as db:
            assert db.execute("SELECT user_id FROM namespaces").fetchall() == [(2002,)]
            assert db.execute("SELECT peer_id FROM peer_cache").fetchall() == [(2002,)]
            assert db.execute("SELECT 1 FROM tasks").fetchone() is None
            assert db.execute("SELECT 1 FROM transfer_history").fetchone() is None
        (download,) = (sandbox.workdir / "out").iterdir()
        assert sha256_file(download) == expected


def test_f11_t1_recover_restores_multiple_namespaces_from_backup(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        for ns in ("default", "alt"):
            bootstrap_authenticated_cluster(runner, cluster, ns=ns)

        in_backup = sandbox.workdir / "multi.backup.tdln"
        runner.run(["backup", "-d", str(in_backup)], env=sandbox.env()).assert_ok()

        clean_sb = Sandbox.create(sandbox.root / "recovered")
        clean_env = clean_sb.env(cluster.dc_map_env())
        runner.run(
            ["recover", "-f", str(in_backup)],
            env=clean_env,
            cwd=clean_sb.workdir,
        ).assert_ok()

        dbs = find_sqlite_dbs(clean_sb)
        assert dbs, "Expected SQLite DB after recovering native backup"
        for db in dbs:
            assert_mode_secure(db, expected_file_mode=0o600, expected_dir_mode=0o700)

        acct = runner.run(
            ["account", "ls", "--json"],
            env=clean_env,
            cwd=clean_sb.workdir,
        ).assert_ok()
        assert {row["namespace"] for row in acct.json()} == {"default", "alt"}

        # Recovered session can authenticate RPCs cleanly against mock DC.
        runner.run(
            ["chat", "ls", "-o", "json"],
            env=clean_env,
            cwd=clean_sb.workdir,
        ).assert_ok()

        verify_backup = clean_sb.workdir / "roundtrip.backup.tdln"
        runner.run(
            ["backup", "-d", str(verify_backup)],
            env=clean_env,
            cwd=clean_sb.workdir,
        ).assert_ok()
        assert set(backup_namespaces(verify_backup)) == {"default", "alt"}
