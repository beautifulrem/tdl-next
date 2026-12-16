from __future__ import annotations

import locale
import os
import signal
import subprocess
import sys
import time
from pathlib import Path
from unittest.mock import Mock, patch

import pytest

from conftest import _resolve_rust_binary
from harness.cli import TdlRunner
from harness.pty_driver import PtySession
from helpers_cluster import ServeHandle
from helpers_media import (
    make_minimal_h264_mp4,
    make_minimal_jpeg,
    non_part_files,
    part_files,
)
from helpers_pty import assert_tui_clean_exit

pytestmark = pytest.mark.selftest


def test_sandbox_strips_ambient_tdl_env_and_isolates_paths(
    sandbox, monkeypatch
) -> None:
    monkeypatch.setenv("TDLN_NS", "leaked_prod_ns")
    monkeypatch.setenv("TDL_NS", "leaked_legacy_ns")
    monkeypatch.setenv("TDLN_PROXY", "socks5://leaked:1080")
    monkeypatch.setenv("TDLN_DISABLE_KEYRING", "0")
    for host_var in (
        "HTTPS_PROXY",
        "all_proxy",
        "NO_PROXY",
        "COLORTERM",
        "CI",
        "RUST_LOG",
    ):
        monkeypatch.setenv(host_var, "leaked")
    env = sandbox.env({"TDLN_MTPROTO_ENDPOINT": "127.0.0.1:9999"})
    assert "TDLN_NS" not in env
    assert "TDL_NS" not in env
    assert "TDLN_PROXY" not in env
    for host_var in (
        "HTTPS_PROXY",
        "all_proxy",
        "NO_PROXY",
        "COLORTERM",
        "CI",
        "RUST_LOG",
    ):
        assert host_var not in env
    assert env["TDLN_DISABLE_KEYRING"] == "1"
    assert env["TDLN_NO_SYSTEM_PROXY"] == "1"
    assert env["TDLN_NO_UPDATE_CHECK"] == "1"
    assert sandbox.env({"TDLN_DISABLE_KEYRING": ""})["TDLN_DISABLE_KEYRING"] == ""
    assert env["TDLN_MTPROTO_ENDPOINT"] == "127.0.0.1:9999"
    assert env["HOME"] == str(sandbox.home)
    assert env["XDG_CONFIG_HOME"] == str(sandbox.xdg_config)
    assert env["XDG_DATA_HOME"] == str(sandbox.xdg_data)
    assert env["NO_COLOR"] == "1"
    assert env["LC_ALL"] == env["LANG"]
    prev_loc = locale.setlocale(locale.LC_CTYPE)
    try:
        locale.setlocale(locale.LC_CTYPE, env["LC_ALL"])
    finally:
        locale.setlocale(locale.LC_CTYPE, prev_loc)


def test_sandbox_non_hermetic_env_keeps_host_settings(sandbox, monkeypatch) -> None:
    monkeypatch.setenv("TDLN_NS", "live_ns")
    monkeypatch.setenv("HTTPS_PROXY", "http://127.0.0.1:3128")
    monkeypatch.delenv("TDLN_DISABLE_KEYRING", raising=False)
    monkeypatch.delenv("TDLN_NO_SYSTEM_PROXY", raising=False)
    env = sandbox.env(hermetic=False)
    assert env["TDLN_NS"] == "live_ns"
    assert env["HTTPS_PROXY"] == "http://127.0.0.1:3128"
    assert "TDLN_DISABLE_KEYRING" not in env
    assert "TDLN_NO_SYSTEM_PROXY" not in env
    assert env["HOME"] == str(sandbox.home)

    # Passing replace_env=True to TdlRunner preserves omitted hermetic overrides and popped XDG vars.
    env.pop("XDG_DATA_HOME", None)
    runner = TdlRunner(Path(sys.executable), sandbox)
    replaced = runner._build_env(env, replace_env=True)
    assert "TDLN_DISABLE_KEYRING" not in replaced
    assert "TDLN_NO_SYSTEM_PROXY" not in replaced
    assert "XDG_DATA_HOME" not in replaced
    assert replaced["HTTPS_PROXY"] == "http://127.0.0.1:3128"


@pytest.mark.parametrize("explicit", [False, True])
def test_binary_resolution_rejects_wrapper_scripts(
    tmp_path: Path, monkeypatch, explicit: bool
) -> None:
    monkeypatch.setattr("conftest.REPO_ROOT", tmp_path)
    wrapper = (
        tmp_path / "target" / "debug" / ("tdln.exe" if os.name == "nt" else "tdln")
    )
    wrapper.parent.mkdir(parents=True)
    wrapper.write_text('#!/bin/sh\nexec /usr/bin/true "$@"\n', encoding="utf-8")
    os.chmod(wrapper, 0o755)
    if explicit:
        monkeypatch.setenv("TDLN_BIN", str(wrapper))
    else:
        monkeypatch.delenv("TDLN_BIN", raising=False)
    with pytest.raises(pytest.fail.Exception, match="not a compiled executable"):
        _resolve_rust_binary("TDLN_BIN", "tdln")

    monkeypatch.setenv("TDLN_BIN", sys.executable)
    assert _resolve_rust_binary("TDLN_BIN", "tdln") == Path(sys.executable).resolve()


@pytest.mark.parametrize("error", [OSError, KeyboardInterrupt])
def test_serve_setup_failure_collects_child(error) -> None:
    runner = Mock(spec=TdlRunner)
    serve = ServeHandle(runner, [], port=1234)
    with (
        patch("helpers_cluster.os.set_blocking", side_effect=[error, None, None]),
        pytest.raises(error),
        serve,
    ):
        pytest.fail("setup unexpectedly succeeded")
    runner.collect.assert_called_once()
    assert serve.proc is None


def test_tdl_runner_streams_and_exit_status(sandbox) -> None:
    with TdlRunner(Path(sys.executable), sandbox) as runner:
        code = "import json, os; print(json.dumps({'ok': True, 'home': os.environ['HOME']}))"
        assert runner.run(["-c", code]).assert_ok().json() == {
            "ok": True,
            "home": str(sandbox.home),
        }
        lines = runner.run(["-c", """print('{"step":1}'); print('{"step":2}')"""])
        assert lines.assert_ok().jsonl() == [{"step": 1}, {"step": 2}]
        fail = runner.run(
            ["-c", "import sys; print('boom', file=sys.stderr); sys.exit(2)"]
        )
        assert "boom" in fail.assert_exit(2).stderr

        # Unspecified stdin must not inherit the caller's terminal.
        read = ["-c", "import sys; print(repr(sys.stdin.read()))"]
        assert runner.run(read, timeout=10).assert_ok().stdout == "''\n"
        assert runner.run(read, input_text="hi").assert_ok().stdout == "'hi'\n"


@pytest.mark.skipif(os.name != "posix", reason="POSIX process groups")
def test_tdl_runner_timeout_reaps_descendants(sandbox, tmp_path: Path) -> None:
    child_pid_file = tmp_path / "tree_child.pid"
    spawn_child = """
import subprocess, sys, time
from pathlib import Path
child = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'])
Path(sys.argv[1]).write_text(str(child.pid))
time.sleep(60)
"""
    with (
        TdlRunner(Path(sys.executable), sandbox) as runner,
        pytest.raises(subprocess.TimeoutExpired),
    ):
        runner.run(["-c", spawn_child, str(child_pid_file)], timeout=1.0)
    child_pid = int(child_pid_file.read_text(encoding="utf-8"))
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        try:
            os.kill(child_pid, 0)
        except ProcessLookupError:
            return
        time.sleep(0.05)
    pytest.fail(f"timed-out CLI left descendant {child_pid} running")


@pytest.mark.parametrize("error", [OSError, KeyboardInterrupt])
def test_tdl_runner_interrupted_communication_reaps_child(sandbox, error) -> None:
    children = []

    def interrupt(proc, *args, **kwargs):
        children.append(proc)
        raise error()

    try:
        with TdlRunner(Path(sys.executable), sandbox) as runner:
            with (
                patch.object(subprocess.Popen, "communicate", interrupt),
                pytest.raises(error),
            ):
                runner.run(["-c", "import time; time.sleep(60)"])
            child = children[0]
            assert child.poll() is not None
            assert child.stdout.closed and child.stderr.closed
    finally:
        for proc in children:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=3)


def test_tdl_runner_explicit_and_context_cleanup(sandbox) -> None:
    sleep = ["-c", "import time; time.sleep(60)"]
    with TdlRunner(Path(sys.executable), sandbox) as runner:
        proc = runner.spawn(sleep)
        assert proc.poll() is None
        killed = runner.collect(proc, sig=signal.SIGKILL, timeout=5)
        assert killed.returncode != 0
        leaked = runner.spawn(sleep)
        assert leaked.poll() is None
    assert leaked.poll() is not None


def test_live_telegram_marker_reports_not_run_blocked(tmp_path: Path) -> None:
    live_test = tmp_path / "test_live_dummy.py"
    live_test.write_text(
        "import pytest\n"
        "@pytest.mark.live_telegram\n"
        "def test_live_requires_creds():\n"
        "    assert False\n",
        encoding="utf-8",
    )
    e2e_dir = Path(__file__).resolve().parent.parent
    env = os.environ.copy()
    env.pop("TDLN_LIVE_TESTS", None)
    env.pop("TDLN_API_ID", None)
    env.pop("TDLN_API_HASH", None)
    env["PYTHONPATH"] = str(e2e_dir)
    proc = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "-c",
            str(e2e_dir / "pyproject.toml"),
            "-p",
            "conftest",
            str(live_test),
        ],
        cwd=str(e2e_dir),
        env=env,
        capture_output=True,
        text=True,
        timeout=60.0,
        check=False,
    )
    # Pytest exits 5 when all collected tests are skipped or 0 depending on version
    assert proc.returncode in (0, 5)
    assert "Not Run / Blocked" in proc.stdout
    assert "LIVE_TELEGRAM: Not Run / Blocked (1 test(s))" in proc.stdout


def test_media_generators() -> None:
    j1 = make_minimal_jpeg(1)
    j2 = make_minimal_jpeg(2)
    assert j1.startswith(b"\xff\xd8") and j1.endswith(b"\xff\xd9")
    assert j1 != j2

    mp4 = make_minimal_h264_mp4()
    assert b"ftyp" in mp4[:16]
    assert b"moov" in mp4 and b"mdat" in mp4


def test_part_filters(tmp_path: Path) -> None:
    sub = tmp_path / "nested"
    sub.mkdir()
    (tmp_path / "done.bin").write_bytes(b"ok")
    (sub / "nested_done.bin").write_bytes(b"ok2")
    (tmp_path / "wip.bin.part").write_bytes(b"partial")
    (sub / "wip2.bin.tmp").write_bytes(b"tmp")
    assert [p.name for p in non_part_files(tmp_path)] == ["done.bin", "nested_done.bin"]
    assert [p.name for p in non_part_files(tmp_path, recursive=False)] == ["done.bin"]
    assert [p.name for p in part_files(tmp_path)] == ["wip2.bin.tmp", "wip.bin.part"]


def test_tui_clean_exit(sandbox) -> None:
    tui_script = (
        "import sys, termios, tty\n"
        "fd = sys.stdin.fileno()\n"
        "orig = termios.tcgetattr(fd)\n"
        "tty.setraw(fd)\n"
        "sys.stdout.write('\\x1b[?1049h\\x1b[?25lREADY\\r\\n')\n"
        "sys.stdout.flush()\n"
        "while sys.stdin.read(1) != 'q':\n"
        "    pass\n"
        "sys.stdout.write('\\x1b[?25h\\x1b[?1049l')\n"
        "sys.stdout.flush()\n"
        "termios.tcsetattr(fd, termios.TCSADRAIN, orig)\n"
    )
    with PtySession(
        [sys.executable, "-c", tui_script],
        env=sandbox.env(),
        cwd=sandbox.workdir,
        cols=80,
        rows=24,
    ) as pty_sess:
        pty_sess.read_until("READY", timeout=5.0)
        assert_tui_clean_exit(pty_sess, timeout=5.0)
