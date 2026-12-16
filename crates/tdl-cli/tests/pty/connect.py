"""Verify the connect indicator for stalled downloads and both login modes."""

import os
import signal
import sys

from helpers import read_output, stalled_endpoint, terminal

_, tdl, home, data, output, qr_data, code_data, dc_key, cdn_key = sys.argv
with stalled_endpoint() as (endpoint, _):
    for args, directory in [
        (["dl", "-u", "https://t.me/c/2001/1", "-d", output], data),
        (["login", "-T", "qr"], qr_data),
        (["login", "-T", "code"], code_data),
    ]:
        env = dict(
            os.environ,
            HOME=home,
            TDLN_DATA_DIR=directory,
            TDLN_MTPROTO_ENDPOINT=endpoint,
            TERM="xterm-256color",
        )
        env.pop("NO_COLOR", None)
        if directory == data:
            env.update(TDLN_TEST_DC_PUBKEY=dc_key, TDLN_TEST_CDN_PUBKEY=cdn_key)
        with terminal([tdl, *args, "--reconnect-timeout", "10s"], env) as (
            proc,
            master,
        ):
            if directory == code_data:
                read_output(master, proc, 5.0, b"phone number:")
                os.write(master, b"+15550001111\r")
            out = read_output(master, proc, 5.0, b"Connecting to Telegram")
            assert b"Connecting to Telegram" in out
            proc.send_signal(signal.SIGINT)
            out += read_output(master, proc, 5.0)
            rc = proc.wait(timeout=5)
            assert rc == 130, f"{args} exited {rc} on SIGINT: {out!r}"
