"""Tier 5: backup/recover/migrate handle SIGINT/SIGTERM cleanly with deterministic exit codes."""

from __future__ import annotations

import os
import re
import secrets
import signal
import time
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from harness.fixtures import build_gotd_session_json, write_file_kv
from harness.pty_driver import PtySession

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier5


def _read_stderr_until(proc: object, needle: bytes, timeout: float = 10.0) -> bytes:
    import select

    stderr_fd = proc.stderr.fileno()  # type: ignore[attr-defined]
    buf = bytearray()
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        rlist, _, _ = select.select([stderr_fd], [], [], 0.05)
        if rlist:
            chunk = proc.stderr.read1(4096)  # type: ignore[attr-defined]
            if not chunk:
                break
            buf.extend(chunk)
            if needle in buf:
                return bytes(buf)
        if proc.poll() is not None:  # type: ignore[attr-defined]
            break
    raise AssertionError(
        f"Timed out waiting for {needle!r} on stderr; got {bytes(buf)!r}"
    )


def test_t5_backup_encrypt_sigterm_at_prompt_exits_143(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    out_file = sandbox.workdir / "sigterm_backup.tdl.enc"
    proc = runner.spawn(
        ["backup", "--encrypt", "-d", str(out_file)],
        stdin_pipe=True,
    )
    try:
        prefix = _read_stderr_until(proc, b"passphrase", timeout=10.0)
        # Keep stdin open until the process handles SIGTERM so proc.communicate()
        # does not race an EOF on the stdin pipe against signal delivery.
        os.killpg(proc.pid, signal.SIGTERM)
        rc = proc.wait(timeout=10.0)
        stderr_rest = proc.stderr.read() if proc.stderr is not None else b""
        stderr_text = (prefix + stderr_rest).decode("utf-8", errors="replace")
    finally:
        if proc.stdin is not None:
            proc.stdin.close()
        if proc.stdout is not None:
            proc.stdout.close()
        if proc.stderr is not None:
            proc.stderr.close()
        if proc.poll() is None:
            os.killpg(proc.pid, signal.SIGKILL)
            proc.wait(timeout=5.0)
    assert rc == 143, f"expected rc 143, got {rc}; stderr={stderr_text!r}"
    assert "interrupted by signal" in stderr_text.lower()
    assert not out_file.exists()


def test_t5_backup_encrypt_pty_sigint_exits_130_and_restores_termios(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    out_file = sandbox.workdir / "sigint_backup.tdl.enc"
    argv = [str(tdl_bin), "backup", "--encrypt", "-d", str(out_file)]
    with PtySession(argv, env=sandbox.env(), cwd=sandbox.workdir, cols=100, rows=28) as pty_sess:
        pty_sess.read_until(re.compile(r"passphrase", re.IGNORECASE), timeout=10.0)
        pty_sess.drain(idle_ms=40.0, max_s=0.2)
        pty_sess.signal(signal.SIGINT)
        rc = pty_sess.wait(timeout=10.0)
        output = pty_sess.raw_output.decode("utf-8", errors="replace").lower()
        assert rc == 130, f"Expected exit 130 on SIGINT, got {rc}: {output}"
        assert "interrupted by signal" in output
        assert pty_sess.slave_termios_is_canonical_echo() is True
    assert not out_file.exists()


def test_t5_migrate_pty_sigint_at_confirm_prompt_exits_130_and_restores_termios(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    sess = build_gotd_session_json(1, "127.0.0.1:10443", secrets.token_bytes(256))
    src_kv = write_file_kv(
        sandbox.workdir / "legacy_data.kv",
        {"default": {"app": b"desktop", "session": sess}},
    )
    argv = [str(tdl_bin), "--storage", f"type=file,path={src_kv}", "migrate"]
    with PtySession(argv, env=sandbox.env(), cwd=sandbox.workdir, cols=100, rows=28) as pty_sess:
        pty_sess.read_until(re.compile(r"continue", re.IGNORECASE), timeout=10.0)
        pty_sess.drain(idle_ms=40.0, max_s=0.2)
        pty_sess.signal(signal.SIGINT)
        rc = pty_sess.wait(timeout=10.0)
        output = pty_sess.raw_output.decode("utf-8", errors="replace").lower()
        assert rc == 130, f"Expected exit 130 on SIGINT at confirm, got {rc}: {output}"
        assert "interrupted by signal" in output
        assert pty_sess.slave_termios_is_canonical_echo() is True
