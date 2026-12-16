"""Check interrupt handling both before a response and after serve is ready."""

import json
import os
import signal
import socket
import subprocess
import sys
import time

from helpers import child, read_output, stalled_endpoint

_, tdl, home, data, output, serve, valid_endpoint, dc_key, cdn_key = sys.argv
base = [tdl, "dl", "-u", "https://t.me/c/2001/1"]
env = dict(os.environ, HOME=home, TDLN_DATA_DIR=data)


def interrupt(proc, sig, expected):
    started = time.monotonic()
    proc.send_signal(sig)
    rc = proc.wait(timeout=2.0)
    elapsed = time.monotonic() - started
    stdout, stderr = proc.communicate(timeout=1.0)
    assert rc == expected, (
        f"{sig}: exit {rc} after {elapsed:.3f}s, {stdout!r} {stderr!r}"
    )
    assert elapsed < 2.0, f"{sig}: shutdown took {elapsed:.3f}s"


for sig, expected in [
    (signal.SIGINT, 130),
    (signal.SIGTERM, 143),
    (signal.SIGHUP, 129),
]:
    if serve == "1":
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = str(sock.getsockname()[1])
        serving = dict(
            env,
            TDLN_MTPROTO_ENDPOINT=valid_endpoint,
            TDLN_TEST_DC_PUBKEY=dc_key,
            TDLN_TEST_CDN_PUBKEY=cdn_key,
        )
        with child(
            [*base, "--serve", "--port", port, "--jsonl"],
            serving,
            stdin=subprocess.DEVNULL,
        ) as proc:
            line = read_output(proc.stdout.fileno(), proc, 8.0, b"\n").splitlines()[0]
            ready = json.loads(line)
            assert ready.get("url") and ready.get("token"), (
                "incomplete serve readiness line"
            )
            interrupt(proc, sig, expected)

    with stalled_endpoint() as (endpoint, accepted):
        stalled = dict(
            env, TDLN_MTPROTO_ENDPOINT=endpoint, TDLN_RECONNECT_TIMEOUT="30s"
        )
        with child([*base, "-d", output], stalled, stdin=subprocess.DEVNULL) as proc:
            assert accepted.wait(timeout=5.0), (
                "download never connected to the stalled endpoint"
            )
            interrupt(proc, sig, expected)
