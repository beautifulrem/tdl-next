"""Helpers for the new-release notice: its cache file, the env that turns it on, PTY runs."""

from __future__ import annotations

import json
import re
import time
from collections.abc import Callable, Mapping, Sequence
from pathlib import Path
from typing import TYPE_CHECKING, Any

from harness.pty_driver import PtySession
from helpers_pty import make_clean_pty_env

if TYPE_CHECKING:
    from conftest import Sandbox

NOTICE_FILE = "update-check.json"
PROMPT = "Update now? [y/N]"
LATEST_PATH = "/repos/beautifulrem/tdl-next/releases/latest"


def notice_env(
    sandbox: Sandbox,
    data_dir: Path | None,
    base_url: str,
    extra: Mapping[str, str] | None = None,
) -> dict[str, str]:
    """A PTY env with the notice on: the hermetic off switch cleared, plain text, and
    ``data_dir`` (when given) holding the notice's cache."""
    env = {
        "TDLN_NO_UPDATE_CHECK": "",
        "TDLN_UPDATE_BASE_URL": base_url,
        "NO_COLOR": "1",
    }
    if data_dir is not None:
        env["TDLN_DATA_DIR"] = str(data_dir)
    env.update(extra or {})
    return make_clean_pty_env(sandbox, env, keep_no_color=True)


def seed_notice(data_dir: Path, **fields: Any) -> Path:
    """Writes the notice cache as if an earlier check had found ``fields``."""
    data_dir.mkdir(parents=True, exist_ok=True)
    path = data_dir / NOTICE_FILE
    path.write_text(json.dumps(fields), encoding="utf-8")
    return path


def read_notice(data_dir: Path) -> dict[str, Any]:
    path = data_dir / NOTICE_FILE
    if not path.is_file():
        return {}
    return json.loads(path.read_text(encoding="utf-8"))


def wait_for_notice(
    data_dir: Path,
    done: Callable[[dict[str, Any]], bool],
    timeout: float = 15.0,
) -> dict[str, Any]:
    """Polls the cache until ``done`` holds: the check runs in a detached child."""
    deadline = time.monotonic() + timeout
    while True:
        try:
            state = read_notice(data_dir)
        except json.JSONDecodeError:
            state = {}
        if done(state):
            return state
        if time.monotonic() >= deadline:
            raise TimeoutError(f"notice cache never settled: {state!r}")
        time.sleep(0.1)


def run_pty(
    argv: Sequence[str],
    env: Mapping[str, str],
    cwd: Path,
    *,
    answer: str | None = None,
    timeout: float = 30.0,
) -> tuple[int, str]:
    """Runs ``argv`` on a terminal and returns its exit code and everything it printed.

    With ``answer``, waits for the update prompt and types it.
    """
    with PtySession(list(argv), env=env, cwd=cwd, cols=120, rows=30) as sess:
        if answer is not None:
            sess.read_until(re.escape(PROMPT), timeout=timeout)
            sess.send(answer)
        rc = sess.wait(timeout=timeout)
        return rc, sess.raw_output.decode("utf-8", errors="replace")


def request_paths(srv: Any) -> list[str]:
    return [path for _method, path in srv.requests]
