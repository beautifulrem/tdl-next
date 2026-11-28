"""Tier 3 Pair 11: CLI `--json`/`--jsonl` + Non-TTY/`NO_COLOR` + Inline Progress + Exit Codes + `doctor`."""

from __future__ import annotations

import fcntl
import json
import os
import pty
import select
import struct
import subprocess
import termios
import time
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from harness.mock_dc_client import MultiDcMockCluster
from harness.mock_net import MockSocks5Server
from harness.pty_driver import VirtualScreen
from helpers_cluster import sha256_file
from helpers_m4 import (
    find_unused_localhost_port,
    has_ansi_csi,
    has_sgr_color,
    make_clean_pty_env,
    provision_mock_session,
    seed_download_files,
    strip_ansi,
)
from helpers_media import non_part_files

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier3


def _run_split_stdout_jsonl_stderr_pty(
    tdl_bin: Path,
    sandbox: Sandbox,
    args: list[str],
    env: dict[str, str],
) -> tuple[int, str, bytes, VirtualScreen, bool]:
    master_fd, slave_fd = pty.openpty()
    winsize = struct.pack("HHHH", 24, 100, 0, 0)
    fcntl.ioctl(slave_fd, termios.TIOCSWINSZ, winsize)
    fcntl.ioctl(master_fd, termios.TIOCSWINSZ, winsize)
    flags = fcntl.fcntl(master_fd, fcntl.F_GETFL)
    fcntl.fcntl(master_fd, fcntl.F_SETFL, flags | os.O_NONBLOCK)

    screen = VirtualScreen(cols=100, rows=24)
    stderr_raw = bytearray()
    stdout_chunks: list[bytes] = []
    proc: subprocess.Popen[bytes] | None = None
    termios_restored = False

    try:
        proc = subprocess.Popen(
            [str(tdl_bin), *args],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=slave_fd,
            cwd=str(sandbox.workdir),
            env=env,
            close_fds=True,
        )
        os.close(slave_fd)
        slave_fd = -1
        assert proc.stdout is not None
        stdout_fd = proc.stdout.fileno()
        sflags = fcntl.fcntl(stdout_fd, fcntl.F_GETFL)
        fcntl.fcntl(stdout_fd, fcntl.F_SETFL, sflags | os.O_NONBLOCK)

        deadline = time.monotonic() + 25.0
        stdout_open = True
        pty_open = True
        while proc.poll() is None or stdout_open:
            if time.monotonic() >= deadline:
                proc.kill()
                raise TimeoutError("Timed out waiting for split stdout/stderr-PTY download")
            watch: list[int] = []
            if pty_open:
                watch.append(master_fd)
            if stdout_open:
                watch.append(stdout_fd)
            if not watch:
                break
            rlist, _, _ = select.select(watch, [], [], 0.05)
            if pty_open and master_fd in rlist:
                try:
                    chunk = os.read(master_fd, 65536)
                    if chunk:
                        stderr_raw.extend(chunk)
                        screen.feed(chunk)
                        for reply in screen.pop_replies():
                            try:
                                os.write(master_fd, reply)
                            except OSError:
                                break
                    else:
                        pty_open = False
                except BlockingIOError:
                    pass
                except OSError:
                    pty_open = False
            if stdout_open and stdout_fd in rlist:
                try:
                    chunk = os.read(stdout_fd, 65536)
                    if chunk:
                        stdout_chunks.append(chunk)
                    else:
                        stdout_open = False
                except BlockingIOError:
                    pass
                except OSError:
                    stdout_open = False

        while True:
            try:
                rem = os.read(master_fd, 65536)
            except (BlockingIOError, OSError):
                break
            if not rem:
                break
            stderr_raw.extend(rem)
            screen.feed(rem)

        while stdout_open:
            try:
                rem_out = os.read(stdout_fd, 65536)
            except (BlockingIOError, OSError):
                break
            if not rem_out:
                stdout_open = False
                break
            stdout_chunks.append(rem_out)

        rc = proc.wait(timeout=5.0)
        # Inspect PTY termios before closing master_fd.
        iflag, oflag, _cflag, lflag = termios.tcgetattr(master_fd)[:4]
        required_lflag = termios.ICANON | termios.ECHO | termios.ISIG
        termios_restored = (
            (lflag & required_lflag) == required_lflag
            and (oflag & termios.OPOST) == termios.OPOST
            and (iflag & termios.ICRNL) == termios.ICRNL
        )
    finally:
        if slave_fd >= 0:
            os.close(slave_fd)
        os.close(master_fd)
        if proc is not None and proc.stdout is not None:
            proc.stdout.close()

    stdout_text = b"".join(stdout_chunks).decode("utf-8", errors="replace")
    return rc, stdout_text, bytes(stderr_raw), screen, termios_restored


@pytest.mark.feature("F19", "F26", "F27")
def test_t3_split_stdout_jsonl_stderr_pty_inline_progress_and_no_color(
    runner: TdlRunner,
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    """Split stdout(pipe --jsonl) / stderr(PTY inline) stays ANSI-free on stdout and respects NO_COLOR."""
    out_color = sandbox.workdir / "split_color"
    out_nocolor = sandbox.workdir / "split_nocolor"
    out_color.mkdir(parents=True, exist_ok=True)
    out_nocolor.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        seeded = seed_download_files(
            cluster, [(11, "split_jsonl.bin", 1024 * 1024, 395)]
        )[0]
        provision_mock_session(runner, sandbox, cluster)

        for out_dir, extra_env, expect_no_color in (
            (out_color, make_clean_pty_env(sandbox, cluster.dc_map_env()), False),
            (
                out_nocolor,
                sandbox.env({**cluster.dc_map_env(), "NO_COLOR": "1"}),
                True,
            ),
        ):
            cluster.faults.inject_stall("upload.getFile", stall_seconds=0.06, times=2)
            rc, stdout_text, stderr_raw, screen, termios_ok = (
                _run_split_stdout_jsonl_stderr_pty(
                    tdl_bin,
                    sandbox,
                    ["dl", "-u", seeded.url, "-d", str(out_dir), "--jsonl"],
                    extra_env,
                )
            )
            assert rc == 0
            assert termios_ok is True
            assert screen.showed_cursor_cleanly is True

            assert not has_ansi_csi(stdout_text)
            lines = [ln for ln in stdout_text.splitlines() if ln.strip()]
            assert lines, "Expected JSONL records on stdout"
            parsed = [json.loads(ln) for ln in lines]
            assert all(isinstance(obj, dict) for obj in parsed)

            rendered_err = strip_ansi(stderr_raw.decode("utf-8", errors="replace")) + "\n" + screen.text()
            assert any(
                tok in rendered_err for tok in ("%", "KiB", "MiB", "KB", "MB", "split_jsonl.bin")
            )
            if expect_no_color:
                assert not has_sgr_color(stderr_raw)

            files = non_part_files(out_dir)
            assert len(files) == 1
            assert sha256_file(files[0]) == seeded.sha256


@pytest.mark.feature("F15", "F26")
def test_t3_doctor_json_proxy_redaction_and_deterministic_exit_codes(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """`doctor --json --proxy` redacts credentials and CLI returns distinct deterministic exit codes."""
    secret_pw = "topsecret99"
    with (
        MultiDcMockCluster() as cluster,
        MockSocks5Server(auth_credentials=("docu", secret_pw)) as socks,
    ):
        doc_res = runner.run(
            ["--proxy", socks.url, "doctor", "--json"],
            env=cluster.dc_map_env(),
            timeout=15.0,
            check=True,
        )
        assert not has_ansi_csi(doc_res.stdout)
        assert secret_pw not in doc_res.stdout
        assert secret_pw not in doc_res.stderr
        doc = doc_res.json()
        assert isinstance(doc, dict) and len(doc) > 0

        usage_res = runner.run(["dl", "--bogus-flag"])
        usage_code = usage_res.returncode
        assert usage_code != 0
        assert usage_res.stdout == "" and usage_res.stderr.strip() != ""
        assert "panicked at" not in usage_res.stderr

        closed_port = find_unused_localhost_port()
        unauth_res = runner.run(
            ["chat", "ls", "-o", "json"],
            env={"TDL_MTPROTO_ENDPOINT": f"127.0.0.1:{closed_port}"},
        )
        assert unauth_res.returncode != 0
        assert unauth_res.returncode != usage_code
        assert unauth_res.stdout == "" and unauth_res.stderr.strip() != ""
        assert "panicked at" not in unauth_res.stderr

        provision_mock_session(runner, sandbox, cluster)

    net_res = runner.run(
        ["chat", "ls", "-o", "json", "--reconnect-timeout", "2s"],
        env={"TDL_MTPROTO_ENDPOINT": f"127.0.0.1:{closed_port}"},
        timeout=15.0,
    )
    assert net_res.returncode != 0
    assert net_res.returncode != usage_code
    assert net_res.stdout == "" and net_res.stderr.strip() != ""
    assert "panicked at" not in net_res.stderr
