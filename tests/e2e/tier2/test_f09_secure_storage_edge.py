"""Feature F09 (Tier 2): Storage permission umask defense, symlink/corrupt/RO failures, concurrency."""

from __future__ import annotations

import os
import re
import secrets
import shlex
import threading
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from harness.fixtures import (
    TdataAccount,
    build_gotd_session_json,
    write_backup_tdl,
    write_tdata,
)
from harness.mock_mtproto import MultiDcMockCluster
from harness.pty_driver import PtySession
from helpers_m2 import (
    assert_mode_secure,
    find_sqlite_dbs,
    headless_env,
    seed_authenticated_env,
)

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def test_f09_t2_loose_umask_does_not_leak_world_readable_secrets(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        cmd = f"umask 0000 && exec {shlex.quote(str(tdl_bin))} login -T code"
        with PtySession(
            ["/bin/sh", "-c", cmd],
            env=headless_env(sandbox, cluster.dc_map_env()),
            cwd=sandbox.workdir,
            cols=100,
            rows=30,
        ) as pty_sess:
            pty_sess.read_until(re.compile(r"phone", re.IGNORECASE), timeout=15.0)
            pty_sess.drain(idle_ms=50.0, max_s=0.3)
            pty_sess.send("+8613858528382\r")

            pty_sess.read_until(re.compile(r"code", re.IGNORECASE), timeout=15.0)
            pty_sess.drain(idle_ms=50.0, max_s=0.3)
            pty_sess.send("12345\r")

            rc = pty_sess.wait(timeout=15.0)
            assert rc == 0

        dbs = find_sqlite_dbs(sandbox)
        assert dbs
        for db in dbs:
            assert_mode_secure(db, expected_file_mode=0o600, expected_dir_mode=0o700)
        for root in (sandbox.xdg_data, sandbox.xdg_config, sandbox.xdg_state, sandbox.home / ".tdl"):
            if not root.exists():
                continue
            for p in root.rglob("*"):
                if p.is_file() and not p.is_symlink():
                    assert (p.stat().st_mode & 0o077) == 0, f"World/group readable file: {p}"


def test_f09_t2_rejects_or_warns_symlink_credential_file(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    outside_target = sandbox.workdir / "outside_target.txt"
    outside_target.write_bytes(b"DO_NOT_OVERWRITE_SECRET")

    # Materialize storage paths first, then replace DB/credential files with symlinks
    with MultiDcMockCluster() as cluster:
        seed_authenticated_env(cluster, sandbox, tdl_bin)

    targets = find_sqlite_dbs(sandbox)
    for root in (sandbox.xdg_data, sandbox.xdg_config, sandbox.xdg_state):
        if root.exists():
            for p in root.rglob("*"):
                if p.is_file() and not p.is_symlink() and p not in targets:
                    targets.append(p)
    assert targets

    for path in targets:
        path.unlink()
        os.symlink(outside_target, path)

    sess = build_gotd_session_json(1, "127.0.0.1:10443", secrets.token_bytes(256))
    backup = write_backup_tdl(
        sandbox.workdir / "sym_recover.backup.tdl",
        {"default": {"app": b"desktop", "session": sess}},
    )
    rec_res = runner.run(
        ["recover", "-f", str(backup)],
        env=headless_env(sandbox),
        input_text="",
    )
    assert "panicked at" not in (rec_res.stdout + rec_res.stderr).lower()
    assert rec_res.returncode != 0, (
        f"Expected recover over symlinked credential storage to fail, got rc=0:\n{rec_res.stdout}"
    )

    acc_res = runner.run(
        ["account", "ls", "--json"],
        env=headless_env(sandbox),
        input_text="",
    )
    assert acc_res.returncode != 0
    assert "panicked at" not in (acc_res.stdout + acc_res.stderr).lower()

    assert outside_target.read_bytes() == b"DO_NOT_OVERWRITE_SECRET"


def test_f09_t2_corrupted_credential_fallback_file_fails_closed(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = seed_authenticated_env(cluster, sandbox, tdl_bin, ns="bad_cred")

        storage_files: list[Path] = []
        for root in (sandbox.xdg_data, sandbox.xdg_config, sandbox.xdg_state, sandbox.home / ".tdl"):
            if root.exists():
                storage_files.extend(
                    p for p in root.rglob("*") if p.is_file() and not p.is_symlink()
                )
        assert storage_files
        for fpath in storage_files:
            fpath.chmod(0o600)
            fpath.write_bytes(b"\x00\xffcorrupt_cipher_payload")

        res = runner.run(
            ["-n", "bad_cred", "chat", "ls", "-o", "json"],
            env=headless_env(sandbox, env),
        )
        assert res.returncode != 0
        combined = (res.stdout + res.stderr).lower()
        assert "panicked at" not in combined
        for parse_err in ("unknown flag", "unexpected argument", "unrecognized", "usage:"):
            assert parse_err not in combined, f"Unexpected CLI parse failure: {combined}"
        assert any(
            w in combined
            for w in (
                "corrupt",
                "storage",
                "sqlite",
                "decrypt",
                "auth",
                "session",
                "login",
                "database",
                "invalid",
                "error",
            )
        ), f"Expected storage/auth/corrupt failure message, got:\n{combined}"


def test_f09_t2_read_only_storage_dir_returns_explicit_error(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    tg_root = sandbox.workdir / "tg_ro"
    write_tdata(
        tg_root / "tdata",
        accounts=[TdataAccount(user_id=776655, main_dc=2)],
        passcode=b"",
        suffix="s",
    )

    ro_dirs = [
        sandbox.xdg_data,
        sandbox.xdg_config,
        sandbox.xdg_state,
        sandbox.home / ".tdl",
    ]
    for d in ro_dirs:
        d.mkdir(parents=True, exist_ok=True)
        d.chmod(0o500)

    try:
        res = runner.run(
            ["login", "-T", "desktop", "-d", str(tg_root)],
            env=headless_env(sandbox),
            input_text="\n",
        )
        assert res.returncode != 0
        combined = (res.stdout + res.stderr).lower()
        assert "panicked at" not in combined
        assert len(combined.strip()) > 0
    finally:
        for d in ro_dirs:
            if d.exists():
                d.chmod(0o700)


def test_f09_t2_concurrent_secret_writes_no_lost_updates(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        results: dict[str, tuple[int, str]] = {}
        errors: list[BaseException] = []

        def _worker(ns_name: str, index: int) -> None:
            try:
                argv = [str(tdl_bin), "-n", ns_name, "login", "-T", "code"]
                with PtySession(
                    argv,
                    env=headless_env(sandbox, cluster.dc_map_env()),
                    cwd=sandbox.workdir,
                    cols=100,
                    rows=30,
                ) as pty_sess:
                    pty_sess.read_until(re.compile(r"phone", re.IGNORECASE), timeout=15.0)
                    pty_sess.drain(idle_ms=30.0, max_s=0.2)
                    pty_sess.send(f"+861380000000{index}\r")
                    pty_sess.read_until(re.compile(r"code", re.IGNORECASE), timeout=15.0)
                    pty_sess.drain(idle_ms=30.0, max_s=0.2)
                    pty_sess.send("12345\r")
                    rc = pty_sess.wait(timeout=15.0)
                    results[ns_name] = (rc, pty_sess.raw_output.decode("utf-8", errors="replace"))
            except BaseException as exc:  # noqa: BLE001
                errors.append(exc)

        threads = [
            threading.Thread(target=_worker, args=(f"ns_{i}", i))
            for i in range(5)
        ]
        for t in threads:
            t.start()
        for t in threads:
            t.join(timeout=30.0)

        assert not errors, f"Concurrent login threads raised errors: {errors!r}"
        for idx in range(5):
            ns_name = f"ns_{idx}"
            rc, out = results[ns_name]
            assert rc == 0, f"Concurrent login for {ns_name} failed ({rc}):\n{out}"

        acct_res = runner.run(
            ["account", "ls", "--json"], env=headless_env(sandbox)
        ).assert_ok()
        for idx in range(5):
            assert f"ns_{idx}" in acct_res.stdout
