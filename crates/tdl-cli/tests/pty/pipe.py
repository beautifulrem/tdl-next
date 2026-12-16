"""Interrupt an open input pipe, then verify the separate EOF path."""

import os
import signal
import subprocess
import sys
import tempfile
import time

from helpers import child, read_output

cmd = [sys.argv[1], "login", "-T", "code"]
with tempfile.TemporaryDirectory() as home:
    env = dict(os.environ, HOME=home, TDLN_DATA_DIR=home, NO_COLOR="1")

    for sig, expected in [(signal.SIGTERM, 143)] * 5 + [(signal.SIGINT, 130)]:
        with child(cmd, env) as proc:
            read_output(proc.stderr.fileno(), proc, 3.0, b"phone")
            started = time.monotonic()
            proc.send_signal(sig)
            rc = proc.wait(timeout=2.0)
            assert rc == expected, f"{sig}: expected {expected}, got {rc}"
            assert time.monotonic() - started < 2.0

    result = subprocess.run(
        cmd, check=False, input=b"", capture_output=True, env=env, timeout=3.0
    )
    assert result.returncode == 2, (
        f"expected usage error on EOF, got {result.returncode}: {result.stderr!r}"
    )
