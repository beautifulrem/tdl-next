"""`backup --encrypt` exits 143/130 on SIGTERM/SIGINT at its passphrase prompt."""

from __future__ import annotations

import contextlib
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


def test_backup_encrypt_sigterm_at_prompt_exits_143(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    out_file = sandbox.workdir / "sigterm_backup.tdln.enc"
    proc = runner.spawn(
        ["backup", "--encrypt", "-d", str(out_file)],
        stdin_pipe=True,
    )
    try:
        prefix = _read_stderr_until(proc, b"passphrase", timeout=10.0)
        # Keep stdin open until the process handles SIGTERM so proc.communicate()
        # does not race an EOF on the stdin pipe against signal delivery.
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        except PermissionError:
            with contextlib.suppress(ProcessLookupError):
                proc.send_signal(signal.SIGTERM)
        rc = proc.wait(timeout=10.0)
        stderr_rest = proc.stderr.read() if proc.stderr is not None else b""
        stderr_text = (prefix + stderr_rest).decode("utf-8", errors="replace")
    finally:
        for stream in (proc.stdin, proc.stdout, proc.stderr):
            if stream is not None:
                with contextlib.suppress(OSError):
                    stream.close()
        if proc.poll() is None:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            except PermissionError:
                with contextlib.suppress(ProcessLookupError):
                    proc.kill()
            with contextlib.suppress(subprocess.TimeoutExpired):
                proc.wait(timeout=5.0)
    assert rc == 143, f"expected rc 143, got {rc}; stderr={stderr_text!r}"
    assert "interrupted by signal" in stderr_text.lower()
    assert not out_file.exists()


def test_backup_encrypt_pty_sigint_exits_130_and_restores_termios(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    out_file = sandbox.workdir / "sigint_backup.tdln.enc"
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
