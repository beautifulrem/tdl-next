from __future__ import annotations

import ctypes
import json
import os
import re
import stat
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.cli import CliResult, TdlRunner
from harness.mock_dc_client import MockUpdateServer
from harness.pty_driver import PtySession
from helpers_cluster import copy_tdl_to_sandbox, sha256_file
from helpers_update import (
    LATEST_PATH,
    PROMPT,
    notice_env,
    read_notice,
    request_paths,
    run_pty,
    seed_notice,
)

if TYPE_CHECKING:
    from conftest import Sandbox

pytestmark = pytest.mark.tier2


@pytest.mark.parametrize("command", ["tui", "account", "notify"])
def test_busy_notice_cache_cannot_keep_commands_alive(
    tdl_bin: Path, sandbox: Sandbox, command: str
) -> None:
    fcntl = pytest.importorskip("fcntl")
    data_dir = sandbox.root / "notices"
    path = seed_notice(
        data_dir, disabled=command == "tui", latest="9.9.9", checked_at=int(time.time())
    )
    before = path.read_bytes()
    lock_path = path.with_suffix(".lock")
    lock_path.touch(mode=0o600)
    with MockUpdateServer() as srv, lock_path.open("r+b") as lock:
        env = notice_env(
            sandbox, data_dir, srv.base_url, {"TDLN_INSTALL_CHANNEL": "standalone"}
        )
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if command == "tui":
            with PtySession(
                [str(tdl_bin), "tui", "--no-animation"],
                env=env,
                cwd=sandbox.workdir,
                cols=100,
                rows=30,
            ) as tui:
                tui.read_until("Transfers", timeout=10, on_screen=True)
                tui.drain(idle_ms=100, max_s=0.3)
                tui.send_key("q")
                assert tui.wait(timeout=3) == 0
        elif command == "account":
            rc, out = run_pty(
                [str(tdl_bin), "account", "ls"], env, sandbox.workdir, timeout=3
            )
            assert rc == 0 and PROMPT not in out
        else:
            result = subprocess.run(
                [str(tdl_bin), "update", "--notify", "off", "--json"],
                cwd=sandbox.workdir,
                env=env,
                capture_output=True,
                text=True,
                timeout=3,
                check=False,
            )
            assert result.returncode != 0
            assert "lock" in result.stderr.lower()
            assert not result.stdout
        assert path.read_bytes() == before
        assert not request_paths(srv)


_LINUX_CAPABILITY_VERSION_3 = 0x20080522
_PR_CAPBSET_DROP = 24
_CAP_DAC_OVERRIDE = 1
_CAP_DAC_READ_SEARCH = 2


class _CapHeader(ctypes.Structure):
    _fields_ = [("version", ctypes.c_uint32), ("pid", ctypes.c_int)]


class _CapData(ctypes.Structure):
    _fields_ = [
        ("effective", ctypes.c_uint32),
        ("permitted", ctypes.c_uint32),
        ("inheritable", ctypes.c_uint32),
    ]


def _drop_dac_override_preexec() -> None:
    libc = ctypes.CDLL(None, use_errno=True)
    hdr = _CapHeader(version=_LINUX_CAPABILITY_VERSION_3, pid=0)
    data = (_CapData * 2)()
    if libc.capget(ctypes.byref(hdr), data) != 0:
        return
    dac_mask = (1 << _CAP_DAC_OVERRIDE) | (1 << _CAP_DAC_READ_SEARCH)
    if (data[0].effective | data[0].permitted | data[0].inheritable) & dac_mask:
        for cap in (_CAP_DAC_OVERRIDE, _CAP_DAC_READ_SEARCH):
            libc.prctl(_PR_CAPBSET_DROP, cap, 0, 0, 0)
        data[0].effective &= ~dac_mask
        data[0].permitted &= ~dac_mask
        data[0].inheritable &= ~dac_mask
        libc.capset(ctypes.byref(hdr), data)


def _run_update_unwritable(
    local_bin: Path,
    local_runner: TdlRunner,
    sandbox: Sandbox,
    base_url: str,
) -> CliResult:
    ro_dir = local_bin.parent
    if os.geteuid() != 0:
        os.chmod(ro_dir, 0o555)
        try:
            return local_runner.run(
                ["update", "--yes"],
                env={"TDLN_UPDATE_BASE_URL": base_url},
            )
        finally:
            os.chmod(ro_dir, 0o755)
    if hasattr(os, "chflags") and hasattr(stat, "UF_IMMUTABLE"):
        os.chflags(ro_dir, stat.UF_IMMUTABLE)
        os.chflags(local_bin, stat.UF_IMMUTABLE)
        try:
            return local_runner.run(
                ["update", "--yes"],
                env={"TDLN_UPDATE_BASE_URL": base_url},
            )
        finally:
            os.chflags(local_bin, 0)
            os.chflags(ro_dir, 0)
    if sys.platform.startswith("linux"):
        os.chmod(ro_dir, 0o555)
        try:
            argv = [str(local_bin), "update", "--yes"]
            t0 = time.monotonic()
            proc = subprocess.run(
                argv,
                cwd=str(sandbox.workdir),
                env=sandbox.env({"TDLN_UPDATE_BASE_URL": base_url}),
                capture_output=True,
                timeout=30.0,
                preexec_fn=_drop_dac_override_preexec,
                check=False,
            )
            return CliResult(
                args=argv,
                returncode=proc.returncode,
                stdout=proc.stdout.decode("utf-8", errors="replace"),
                stderr=proc.stderr.decode("utf-8", errors="replace"),
                duration_s=time.monotonic() - t0,
            )
        finally:
            os.chmod(ro_dir, 0o755)
    os.chmod(ro_dir, 0o555)
    try:
        return local_runner.run(
            ["update", "--yes"],
            env={"TDLN_UPDATE_BASE_URL": base_url},
        )
    finally:
        os.chmod(ro_dir, 0o755)


def test_f24_t2_tampered_archive_rejected_binary_preserved(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Tampered release archive fails checksum verification and preserves existing binary."""
    local_bin, local_runner = copy_tdl_to_sandbox(runner, "tamper_arc")
    orig_sha = sha256_file(local_bin)
    try:
        with MockUpdateServer(tag_name="v9.9.9", tamper_archive=True) as srv:
            res = local_runner.run(
                ["update", "--yes"],
                env={"TDLN_UPDATE_BASE_URL": srv.base_url},
            )
            res.assert_exit(6)
            assert "panicked at" not in res.stderr
            assert "sha-256 mismatch" in res.stderr.lower(), (
                f"Expected SHA-256 mismatch rejection before extraction, got:\n{res.stderr}"
            )
            assert sha256_file(local_bin) == orig_sha
    finally:
        local_runner.cleanup()


def test_f24_t2_tampered_checksum_rejected_binary_preserved(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Tampered `tdln_checksums.txt` fails verification and preserves existing binary."""
    local_bin, local_runner = copy_tdl_to_sandbox(runner, "tamper_sum")
    orig_sha = sha256_file(local_bin)
    try:
        with MockUpdateServer(tag_name="v9.9.9", tamper_checksum=True) as srv:
            res = local_runner.run(
                ["update", "--yes"],
                env={"TDLN_UPDATE_BASE_URL": srv.base_url},
            )
            res.assert_exit(6)
            assert "panicked at" not in res.stderr
            assert "sha-256 mismatch" in res.stderr.lower(), (
                f"Expected SHA-256 mismatch rejection, got:\n{res.stderr}"
            )
            assert sha256_file(local_bin) == orig_sha
    finally:
        local_runner.cleanup()


def test_f24_t2_http_404_release_fails_cleanly_binary_preserved(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """HTTP 404 from update server fails cleanly with non-zero exit and intact binary."""
    local_bin, local_runner = copy_tdl_to_sandbox(runner, "err_404")
    orig_sha = sha256_file(local_bin)
    try:
        with MockUpdateServer(return_404=True) as srv:
            res = local_runner.run(
                ["update", "--yes"],
                env={"TDLN_UPDATE_BASE_URL": srv.base_url},
            )
            res.assert_exit(6)
            assert "panicked at" not in res.stderr
            assert "not found" in res.stderr.lower(), (
                f"Expected HTTP 404 not-found diagnostic, got:\n{res.stderr}"
            )
            assert sha256_file(local_bin) == orig_sha
    finally:
        local_runner.cleanup()


def test_f24_t2_unwritable_binary_dir_fails_with_permission_error(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Unwritable binary directory fails cleanly with clear permission error."""
    local_bin, local_runner = copy_tdl_to_sandbox(runner, "ro_bin_dir")
    orig_sha = sha256_file(local_bin)
    try:
        with MockUpdateServer(tag_name="v9.9.9") as srv:
            res = _run_update_unwritable(local_bin, local_runner, sandbox, srv.base_url)

            res.assert_exit(5)
            stderr_lower = res.stderr.lower()
            assert "panicked at" not in stderr_lower
            assert any(
                w in stderr_lower
                for w in ("permission denied", "read-only", "operation not permitted")
            ), f"Expected permission/unwritable error diagnostic, got:\n{res.stderr}"
            assert sha256_file(local_bin) == orig_sha
    finally:
        local_runner.cleanup()


def test_f24_t2_self_signed_tls_server_rejected_strict_tls(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Self-signed TLS update server is rejected cleanly under strict TLS verification."""
    with MockUpdateServer(tag_name="v9.9.9", use_tls=True) as srv:
        res = runner.run(
            ["update", "--dry-run"],
            env={"TDLN_UPDATE_BASE_URL": srv.base_url},
        )
        res.assert_exit(4)
        stderr_lower = res.stderr.lower()
        assert "panicked at" not in stderr_lower
        assert any(
            w in stderr_lower
            for w in ("certificate", "tls", "unknown issuer", "error sending request")
        ), f"Expected TLS rejection diagnostic, got:\n{res.stderr}"


def test_update_offer_is_claimed_before_waiting_for_an_answer(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    data_dir = sandbox.root / "shared_notice"
    seed_notice(data_dir, latest="9.9.9", checked_at=int(time.time()))
    env = notice_env(
        sandbox,
        data_dir,
        "http://127.0.0.1:9",
        {"TDLN_INSTALL_CHANNEL": "standalone"},
    )
    argv = [str(runner.bin_path), "account", "ls"]
    with PtySession(argv, env=env, cwd=sandbox.workdir, cols=120, rows=30) as first:
        first.read_until(re.escape(PROMPT), timeout=15)
        assert read_notice(data_dir).get("reminded") == "9.9.9"
        rc, out = run_pty(argv, env, sandbox.workdir, timeout=15)
        assert rc == 0 and "is available" not in out, out
        first.send("n\r")
        assert first.wait(timeout=15) == 0
    assert read_notice(data_dir)["skipped"] == "9.9.9"


def test_f24_t2_only_n_skips_a_release_and_notify_off_silences_notices(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Enter or end of input asks again tomorrow; `n` skips that release for good while a
    newer one is still offered; `update --notify off` stops notices and checks until `on`."""
    local_bin, local_runner = copy_tdl_to_sandbox(runner, "skip_bin")
    orig_sha = sha256_file(local_bin)
    data_dir = sandbox.root / "skip_data"
    now = int(time.time())
    account_ls = [str(local_bin), "account", "ls"]
    try:
        # The last run starts a check: serving the release cached by then keeps the answer
        # the same whichever of that check and the notice comes first.
        with MockUpdateServer(tag_name="v9.9.11") as srv:
            env = notice_env(sandbox, data_dir, srv.base_url)

            seed_notice(data_dir, latest="9.9.9", checked_at=now)
            rc, out = run_pty(account_ls, env, sandbox.workdir, answer="\r")
            assert rc == 0, out
            assert "Asking again tomorrow" in out
            state = read_notice(data_dir)
            assert state["reminded"] == "9.9.9" and state.get("skipped") is None
            rc, out = run_pty(account_ls, env, sandbox.workdir)
            assert "is available" not in out

            # End of input (Ctrl-D) is no answer either.
            seed_notice(data_dir, latest="9.9.9", checked_at=now)
            rc, out = run_pty(account_ls, env, sandbox.workdir, answer="\x04")
            assert rc == 0, out
            assert read_notice(data_dir).get("skipped") is None

            seed_notice(data_dir, latest="9.9.9", checked_at=now)
            rc, out = run_pty(account_ls, env, sandbox.workdir, answer="n\r")
            assert rc == 0, out
            assert "Not asking about 9.9.9 again" in out
            assert read_notice(data_dir)["skipped"] == "9.9.9"
            rc, out = run_pty(account_ls, env, sandbox.workdir)
            assert "is available" not in out

            seed_notice(data_dir, latest="9.9.10", skipped="9.9.9", checked_at=now)
            rc, out = run_pty(account_ls, env, sandbox.workdir, answer="\r")
            assert "tdln 9.9.10 is available" in out

            res = local_runner.run(
                ["update", "--notify", "off"], env={"TDLN_DATA_DIR": str(data_dir)}
            ).assert_ok()
            assert "Update notices off" in res.stdout
            state = read_notice(data_dir)
            assert state["disabled"] is True
            # Off holds even with a newer release cached and a check overdue.
            state.update(latest="9.9.11", checked_at=0, reminded=None)
            (data_dir / "update-check.json").write_text(
                json.dumps(state), encoding="utf-8"
            )
            rc, out = run_pty(account_ls, env, sandbox.workdir)
            assert rc == 0 and "is available" not in out, out
            assert LATEST_PATH not in request_paths(srv)

            res = local_runner.run(
                ["--json", "update", "--notify", "on"],
                env={"TDLN_DATA_DIR": str(data_dir)},
            ).assert_ok()
            assert json.loads(res.stdout) == {"notify": True}
            rc, out = run_pty(account_ls, env, sandbox.workdir, answer="\r")
            assert "tdln 9.9.11 is available" in out
        assert sha256_file(local_bin) == orig_sha
    finally:
        local_runner.cleanup()


@pytest.mark.parametrize(
    ("status", "header", "retryable", "wait"),
    [
        (401, None, False, None),
        (429, "37", True, 37),
        (429, "bad", True, None),
        (503, "3", True, 3),
        (403, "10", True, 10),
    ],
)
def test_http_retry_hints(
    status: int,
    header: str | None,
    retryable: bool,
    wait: int | None,
    runner: TdlRunner,
) -> None:
    seen: list[int] = []

    class Reply(BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            seen.append(status)
            self.send_response(status)
            if header is not None:
                self.send_header("Retry-After", header)
            self.send_header("Content-Length", "0")
            self.end_headers()

        def log_message(self, *_args: object, **_kwargs: object) -> None:
            """Keep HTTP request logs out of the test output."""

    with HTTPServer(("127.0.0.1", 0), Reply) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            res = runner.run(
                ["update", "--dry-run", "--json", "--json-errors"],
                env={
                    "TDLN_UPDATE_BASE_URL": f"http://127.0.0.1:{server.server_port}",
                    "TDLN_NO_SYSTEM_PROXY": "1",
                },
                timeout=10,
            )
            assert seen
            assert res.returncode == 4
            rec = json.loads(res.stderr.splitlines()[-1])
            assert rec["category"] == "network"
            assert rec["retryable"] is retryable
            if wait is None:
                assert "retry_after" not in rec
            else:
                assert rec["retry_after"] == wait
            if status == 429 or (status == 403 and wait is not None):
                assert rec["code"] == "rate_limited"
        finally:
            server.shutdown()
            thread.join(timeout=3)
