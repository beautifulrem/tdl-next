"""Check terminal styling, non-interactive rejection and restoration after SIGINT."""

import os
import signal
import subprocess
import sys
import tempfile

from helpers import assert_termios_restored, read_output, terminal

tdl = sys.argv[1]
with tempfile.TemporaryDirectory() as home:
    base = dict(os.environ, HOME=home, TERM="xterm-256color")
    base.pop("NO_COLOR", None)
    for args, env in [
        (["--help"], dict(base, NO_COLOR="1", CLICOLOR_FORCE="1", FORCE_COLOR="1")),
        (["--no-color", "--help"], base),
    ]:
        with terminal([tdl, *args], env) as (proc, master):
            out = read_output(master, proc, 2.0)
            assert proc.wait(timeout=5.0) == 0, args
            assert b"\x1b[" not in out, f"ANSI leaked under {args}: {out!r}"

    if sys.argv[2] == "1":
        env = dict(os.environ, HOME=home)
        result = subprocess.run(
            [tdl, "tui"],
            check=False,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            env=env,
            timeout=10.0,
        )
        assert result.returncode == 2
        assert result.stdout == b""
        assert result.stderr.strip() and b"\x1b[" not in result.stderr

        with terminal([tdl, "tui"], env, start_new_session=True) as (proc, master):
            read_output(master, proc, 5.0, b"Transfers")
            proc.send_signal(signal.SIGINT)
            read_output(master, proc, 5.0)
            assert proc.wait(timeout=5.0) == 130
            assert_termios_restored(master, check_opost=True)
