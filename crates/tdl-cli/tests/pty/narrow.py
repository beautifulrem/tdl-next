import json
import os
import re
import sys
import unicodedata

from helpers import read_output, terminal

TDL = sys.argv[1]
DATA_DIR = sys.argv[2]
OUT_DIR = sys.argv[3]
ENDPOINT = sys.argv[4]
DC_PEM = sys.argv[5]
CDN_PEM = sys.argv[6]
URLS = sys.argv[7:]


def display_width(s):
    w = 0
    for ch in s:
        if unicodedata.combining(ch):
            continue
        ea = unicodedata.east_asian_width(ch)
        w += 2 if ea in ("W", "F") else 1
    return w


env = os.environ.copy()
env["TDLN_DATA_DIR"] = DATA_DIR
env["TDLN_MTPROTO_ENDPOINT"] = ENDPOINT
env["TDLN_TEST_DC_PUBKEY"] = DC_PEM
env["TDLN_TEST_CDN_PUBKEY"] = CDN_PEM
env["TDLN_LIMIT"] = "8"
env["TDLN_SIZE"] = "131072"
env["TERM"] = "xterm-256color"

cmd = [TDL, "dl", "-d", OUT_DIR, "--template", "{{ .FileName }}", "--json"]
for u in URLS:
    cmd.extend(["-u", u])

with terminal(cmd, env, rows=12, cols=30, capture_stdout=True, interactive=False) as (
    proc,
    master,
):
    stderr_raw = read_output(master, proc, 10.0)
    stdout_bytes, _ = proc.communicate(timeout=15.0)

assert proc.returncode == 0, f"dl failed rc={proc.returncode} stderr={stderr_raw!r}"
assert b"\x1b[" not in stdout_bytes, f"ANSI leaked onto stdout: {stdout_bytes!r}"
parsed = json.loads(stdout_bytes.decode("utf-8"))
assert len(parsed["completed"]) == len(URLS), (
    f"expected {len(URLS)} downloads, got {parsed}"
)

# Verify stderr PTY received inline progress and never exceeded 30 cols or 8 rows
text = stderr_raw.decode("utf-8", errors="replace")
assert "\x1b[?25l" in text and "\x1b[?25h" in text, (
    f"missing cursor hide/show in {text!r}"
)
assert "\x1b[6n" not in stdout_bytes.decode("utf-8", errors="replace")

# Cursor Up starts a redraw, or just CR when the previous frame had one row.
# A CRLF is a normal line break. Cursor Next Line reuses an existing row.
clean_frames = re.split(r"\x1b\[\d+A\r?|\r(?!\n)", text)
ansi_re = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]")
# Finished files scroll up above the live rows; the live viewport starts at the header.
header_re = re.compile(r"^\S \d+/\d+")
for frame in clean_frames:
    lines = [ansi_re.sub("", line) for line in re.split(r"\r?\n|\x1b\[1E", frame)]
    # Count skipped, unchanged rows inside the frame, excluding the final newline.
    while lines and not lines[-1]:
        lines.pop()
    live = next(
        (lines[i:] for i, line in enumerate(lines) if header_re.match(line)),
        lines,
    )
    assert len(live) <= 8, f"frame exceeded 8 rows ({len(live)}): {live!r}"
    for line in lines:
        w = display_width(line)
        assert w <= 30, f"line width {w} > 30: {line!r}"
