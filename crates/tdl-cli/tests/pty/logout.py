"""Verify the connect indicator is retired before the logout receipt."""

import os
import sys

from helpers import read_output, stalled_endpoint, terminal

_, tdl, home, data, dc_key, cdn_key = sys.argv
with stalled_endpoint() as (endpoint, _):
    env = dict(
        os.environ,
        HOME=home,
        TDLN_DATA_DIR=data,
        TDLN_MTPROTO_ENDPOINT=endpoint,
        TDLN_TEST_DC_PUBKEY=dc_key,
        TDLN_TEST_CDN_PUBKEY=cdn_key,
        TERM="xterm-256color",
    )
    env.pop("NO_COLOR", None)
    with terminal([tdl, "logout", "--reconnect-timeout", "2s"], env) as (proc, master):
        out = read_output(master, proc, 15.0)
        rc = proc.wait(timeout=15)
text = out.decode("utf-8", "replace")
assert rc == 0, f"logout exited {rc}: {text!r}"
assert "Connecting to Telegram" in text, f"indicator never drawn: {text!r}"
receipt = text.index("Logged out of namespace")
before, after = text[:receipt], text[receipt:]
# The receipt starts its own line: the indicator line was erased right before it.
receipt_line = before.replace("\r\x1b[2K", "\n").rsplit("\n", 1)[-1]
assert "Telegram" not in receipt_line, f"receipt shares the indicator line: {text!r}"
# Nothing is drawn or erased after the receipt.
assert "Connecting to Telegram" not in after and "\x1b[2K" not in after, (
    f"indicator after receipt: {text!r}"
)
