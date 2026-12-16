"""`backup --encrypt` exits 143/130 on SIGTERM/SIGINT at its passphrase prompt."""

from __future__ import annotations

import os
import re
import signal
import subprocess
import time
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.pty_driver import PtySession

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def _read_stderr_until(
    proc: subprocess.Popen[bytes], needle: bytes, timeout: float = 10.0
) -> bytes:
    import select

    assert proc.stderr is not None
    stderr_fd = proc.stderr.fileno()
    buf = bytearray()
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        rlist, _, _ = select.select([stderr_fd], [], [], 0.05)
        if rlist:
            chunk = os.read(stderr_fd, 4096)
            if not chunk:
                break
            buf.extend(chunk)
            if needle in buf:
                return bytes(buf)
        if proc.poll() is not None:
            break
    raise AssertionError(
        f"Timed out waiting for {needle!r} on stderr; got {bytes(buf)!r}"
    )


def test_backup_encrypt_sigterm_at_prompt_exits_143(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    out_file = sandbox.workdir / "sigterm_backup.tdln.enc"
    proc = runner.spawn(
        ["backup", "--encrypt", "-d", str(out_file)],
        stdin_pipe=True,
    )
    prefix = _read_stderr_until(proc, b"passphrase")
    # Let the signal reach the prompt before communicate closes stdin.
    proc.send_signal(signal.SIGTERM)
    proc.wait(timeout=10.0)
    result = runner.collect(proc).assert_exit(143)
    assert (
        "interrupted by signal"
        in (prefix.decode(errors="replace") + result.stderr).lower()
    )
    assert not out_file.exists()


def test_backup_encrypt_pty_sigint_exits_130_and_restores_termios(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    out_file = sandbox.workdir / "sigint_backup.tdln.enc"
    argv = [str(tdl_bin), "backup", "--encrypt", "-d", str(out_file)]
    with PtySession(
        argv, env=sandbox.env(), cwd=sandbox.workdir, cols=100, rows=28
    ) as pty_sess:
        pty_sess.read_until(re.compile(r"passphrase", re.IGNORECASE), timeout=10.0)
        pty_sess.drain(idle_ms=40.0, max_s=0.2)
        pty_sess.signal(signal.SIGINT)
        rc = pty_sess.wait(timeout=10.0)
        output = pty_sess.raw_output.decode("utf-8", errors="replace").lower()
        assert rc == 130, f"Expected exit 130 on SIGINT, got {rc}: {output}"
        assert "interrupted by signal" in output
        assert pty_sess.slave_termios_is_canonical_echo() is True
    assert not out_file.exists()
