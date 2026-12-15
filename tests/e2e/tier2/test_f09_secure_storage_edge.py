"""Feature F09 (Tier 2): Storage permission umask defense, symlink/corrupt/RO failures, concurrency."""

from __future__ import annotations

import json
import os
import re
import shlex
import signal
import subprocess
import threading
import time
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import (
    TdataAccount,
    write_tdata,
)
from harness.mock_dc_client import MultiDcMockCluster
from harness.pty_driver import PtySession
from helpers_cluster import bootstrap_authenticated_cluster, login, seed_file
from helpers_pty import wait_for_cluster_rpc
from helpers_state import assert_mode_secure, find_sqlite_dbs

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def test_account_list_reports_locked_vault_without_requiring_active_session(
    runner: TdlRunner,
) -> None:
    unlocked = {"TDLN_VAULT_PASSPHRASE": "temporary test passphrase"}
    with MultiDcMockCluster() as cluster:
        login(runner, cluster, env=unlocked).assert_ok()
    args = ["account", "ls", "--json"]
    locked = runner.run(args, env={"TDLN_VAULT_PASSPHRASE": ""}).assert_ok()
    assert locked.json() == []
    assert "default" in locked.stderr and "TDLN_VAULT_PASSPHRASE" in locked.stderr
    assert "corrupted" not in locked.stderr
    assert (
        runner.run(args, env=unlocked).assert_ok().json()[0]["namespace"] == "default"
    )


@pytest.mark.parametrize("name", ["SIGINT", "SIGTERM", "SIGHUP"])
def test_f09_signal_interrupts_vault_lock_wait(
    tdl_bin: Path, sandbox: Sandbox, name: str
) -> None:
    fcntl = pytest.importorskip("fcntl")
    sig = getattr(signal, name)
    data = sandbox.root / "locked"
    data.mkdir(mode=0o700)
    path = data / "vault.lock"
    path.touch(mode=0o600)
    with path.open("r+b") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        proc = subprocess.Popen(
            [str(tdl_bin), "account", "ls"],
            cwd=sandbox.workdir,
            env=sandbox.env({"TDLN_DATA_DIR": str(data)}),
            stdin=subprocess.DEVNULL,
        )
        try:
            # The signal handler is installed before SQLite opens.
            deadline = time.monotonic() + 10
            while not (data / "tdln.sqlite-wal").exists():
                assert proc.poll() is None and time.monotonic() < deadline
                time.sleep(0.01)
            with pytest.raises(subprocess.TimeoutExpired):
                proc.wait(timeout=0.15)
            proc.send_signal(sig)
            assert proc.wait(timeout=3) == 128 + sig
        finally:
            fcntl.flock(lock, fcntl.LOCK_UN)
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)


@pytest.mark.parametrize("name", ["SIGINT", "SIGTERM", "SIGHUP"])
def test_serve_signal_interrupts_token_lock_wait(
    runner: TdlRunner, sandbox: Sandbox, name: str
) -> None:
    fcntl = pytest.importorskip("fcntl")
    sig = getattr(signal, name)
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(cluster, file_id=9091)
        (path,) = sandbox.root.rglob("vault.lock")
        with path.open("r+b") as lock:
            # Allow session reads, but block the exclusive token lookup.
            fcntl.flock(lock, fcntl.LOCK_SH | fcntl.LOCK_NB)
            args = ["dl", "-u", "https://t.me/c/2001/11", "--serve", "--port", "0"]
            if name == "SIGTERM":
                args.append("--takeout")
            proc = runner.spawn([*args, "--json-errors"], env=env)
            assert wait_for_cluster_rpc(cluster, "channels.getMessages")
            with pytest.raises(subprocess.TimeoutExpired):
                proc.wait(timeout=0.15)
            res = runner.kill_and_collect(proc, sig=sig, timeout=3)
            res.assert_exit(128 + sig)
            assert not res.stdout
            event = json.loads(res.stderr.splitlines()[-1])
            assert event["category"] == "signal" and event["exit_code"] == 128 + sig
            if name == "SIGTERM":
                assert any(
                    e.rpc_name == "account.finishTakeoutSession"
                    for e in cluster.state.audit_log
                )


def test_f09_t2_loose_umask_does_not_leak_world_readable_secrets(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        cmd = f"umask 0000 && exec {shlex.quote(str(tdl_bin))} login -T code"
        with PtySession(
            ["/bin/sh", "-c", cmd],
            env=sandbox.env(cluster.dc_map_env()),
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
        for root in (
            sandbox.xdg_data,
            sandbox.xdg_config,
            sandbox.xdg_state,
            sandbox.home / ".tdl-next",
        ):
            if not root.exists():
                continue
            for p in root.rglob("*"):
                if p.is_file() and not p.is_symlink():
                    assert (p.stat().st_mode & 0o077) == 0, (
                        f"World/group readable file: {p}"
                    )


def _find_vault_files(sandbox: Sandbox, names: frozenset[str]) -> list[Path]:
    found: list[Path] = []
    for root in (
        sandbox.xdg_data,
        sandbox.xdg_config,
        sandbox.xdg_state,
        sandbox.home / ".tdl-next",
    ):
        if root.exists():
            for p in root.rglob("*"):
                if (
                    p.name in names
                    and p.is_file()
                    and not p.is_symlink()
                    and p not in found
                ):
                    found.append(p)
    return found


def test_f09_t2_rejects_or_warns_symlink_credential_file(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    outside_target = sandbox.workdir / "outside_target.txt"
    outside_target.write_bytes(b"DO_NOT_OVERWRITE_SECRET")

    # Materialize storage paths and a native backup first, then replace vault files with symlinks
    # while leaving tdln.sqlite intact so SecretStore symlink rejection is exercised end-to-end.
    backup = sandbox.workdir / "sym_recover.backup.tdln"
    with MultiDcMockCluster() as cluster:
        bootstrap_authenticated_cluster(runner, cluster, pty=True)
        runner.run(
            ["backup", "-d", str(backup)],
            env=sandbox.env(),
        ).assert_ok()

    vault_targets = _find_vault_files(
        sandbox, frozenset({"vault.enc", "vault.key", "vault.lock"})
    )
    assert vault_targets, "Expected encrypted vault files under sandbox data directory"
    vault_backups = [(path, path.read_bytes()) for path in vault_targets]

    for path in vault_targets:
        path.unlink()
        os.symlink(outside_target, path)

    rec_res = runner.run(
        ["recover", "-f", str(backup)],
        env=sandbox.env(),
        input_text="",
    )
    rec_combined = (rec_res.stdout + rec_res.stderr).lower()
    assert "panicked at" not in rec_combined
    assert rec_res.returncode != 0, (
        f"Expected recover over symlinked credential vault to fail, got rc=0:\n{rec_res.stdout}"
    )
    assert any(w in rec_combined for w in ("symlink", "unsafe", "vault")), (
        f"Expected SecretStore symlink rejection diagnostic, got:\n{rec_combined}"
    )

    acc_res = runner.run(
        ["account", "ls", "--json"],
        env=sandbox.env(),
        input_text="",
    )
    acc_combined = (acc_res.stdout + acc_res.stderr).lower()
    assert acc_res.returncode != 0
    assert "panicked at" not in acc_combined
    assert any(w in acc_combined for w in ("symlink", "unsafe", "vault")), (
        f"Expected SecretStore symlink rejection diagnostic, got:\n{acc_combined}"
    )
    assert outside_target.read_bytes() == b"DO_NOT_OVERWRITE_SECRET"

    # Restore valid vault files so the SQLite symlink check below cannot false-pass via SecretStore.
    for path, content in vault_backups:
        path.unlink()
        path.write_bytes(content)
        path.chmod(0o600)

    # Also verify symlinked SQLite database files are rejected explicitly without touching the target.
    db_targets = find_sqlite_dbs(sandbox)
    assert db_targets
    for db_path in db_targets:
        db_path.unlink()
        os.symlink(outside_target, db_path)

    db_acc_res = runner.run(
        ["account", "ls", "--json"],
        env=sandbox.env(),
        input_text="",
    )
    db_combined = (db_acc_res.stdout + db_acc_res.stderr).lower()
    db_acc_res.assert_exit(5)
    assert "panicked at" not in db_combined
    assert "symlink" in db_combined and any(
        p.name.lower() in db_combined for p in db_targets
    ), f"Expected explicit SQLite symlink rejection diagnostic, got:\n{db_combined}"
    assert outside_target.read_bytes() == b"DO_NOT_OVERWRITE_SECRET"


def test_f09_t2_corrupted_credential_fallback_file_fails_closed(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        bootstrap_authenticated_cluster(runner, cluster, ns="bad_cred", pty=True)
        env = cluster.dc_map_env()

        # Corrupt only the encrypted credential vault files (leaving tdln.sqlite intact)
        # so SecretStore decryption fails closed rather than short-circuiting in SQLite open.
        vault_files = _find_vault_files(sandbox, frozenset({"vault.enc", "vault.key"}))
        assert vault_files, "Expected vault.enc/vault.key under sandbox data directory"
        for fpath in vault_files:
            fpath.chmod(0o600)
            fpath.write_bytes(b"\x00\xffcorrupt_cipher_payload")

        res = runner.run(
            ["-n", "bad_cred", "chat", "ls", "-o", "json"],
            env=sandbox.env(env),
        )
        assert res.returncode != 0
        combined = (res.stdout + res.stderr).lower()
        assert "panicked at" not in combined
        for parse_err in (
            "unknown flag",
            "unexpected argument",
            "unrecognized",
            "usage:",
        ):
            assert parse_err not in combined, (
                f"Unexpected CLI parse failure: {combined}"
            )
        assert any(
            w in combined
            for w in (
                "vault",
                "corrupt",
                "decrypt",
                "authentication failed",
                "secret",
            )
        ), f"Expected SecretStore vault corruption failure message, got:\n{combined}"


def test_f09_t2_read_only_storage_dir_returns_explicit_error(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    if os.geteuid() == 0:
        pytest.skip("root bypasses POSIX 0o500 directory permissions")

    tg_root = sandbox.workdir / "tg_ro"
    write_tdata(
        tg_root / "tdata",
        accounts=[TdataAccount(user_id=776655, main_dc=2)],
        passcode=b"",
        suffix="s",
    )

    # tdln re-applies 0700 to its own data dir, so make the parent read-only instead
    # and leave `~/.tdl-next` to be created (and fail) on first use.
    ro_dirs = [sandbox.home]
    assert not (sandbox.home / ".tdl-next").exists()
    for d in ro_dirs:
        d.chmod(0o500)

    try:
        res = runner.run(
            ["login", "-T", "desktop", "-d", str(tg_root)],
            env=sandbox.env(),
            input_text="\n",
        )
        assert res.returncode == 5, (
            f"Expected storage/I/O exit code 5 on read-only home, got {res.returncode}:\n"
            f"stdout={res.stdout}\nstderr={res.stderr}"
        )
        combined = (res.stdout + res.stderr).lower()
        assert "panicked at" not in combined
        assert any(
            w in combined
            for w in ("permission denied", "read-only", "cannot prepare", "i/o error")
        ), f"Expected explicit read-only storage error diagnostic, got:\n{combined}"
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
                    env=sandbox.env(cluster.dc_map_env()),
                    cwd=sandbox.workdir,
                    cols=100,
                    rows=30,
                ) as pty_sess:
                    pty_sess.read_until(
                        re.compile(r"phone", re.IGNORECASE), timeout=15.0
                    )
                    pty_sess.drain(idle_ms=30.0, max_s=0.2)
                    pty_sess.send(f"+861380000000{index}\r")
                    pty_sess.read_until(
                        re.compile(r"code", re.IGNORECASE), timeout=15.0
                    )
                    pty_sess.drain(idle_ms=30.0, max_s=0.2)
                    pty_sess.send("12345\r")
                    rc = pty_sess.wait(timeout=15.0)
                    results[ns_name] = (
                        rc,
                        pty_sess.raw_output.decode("utf-8", errors="replace"),
                    )
            except BaseException as exc:  # noqa: BLE001
                errors.append(exc)

        threads = [
            threading.Thread(target=_worker, args=(f"ns_{i}", i)) for i in range(5)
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
            ["account", "ls", "--json"], env=sandbox.env()
        ).assert_ok()
        for idx in range(5):
            assert f"ns_{idx}" in acct_res.stdout
