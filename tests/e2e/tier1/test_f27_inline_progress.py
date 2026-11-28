from __future__ import annotations

import fcntl
import hashlib
import json
import os
import pty
import select
import struct
import subprocess
import termios
import time
from pathlib import Path

import pytest
from harness.fixtures import write_media_file
from harness.mock_dc_client import MultiDcMockCluster
from harness.pty_driver import PtySession, VirtualScreen
from helpers_m4 import (
    has_ansi_csi,
    make_clean_pty_env,
    provision_mock_session,
    seed_download_files,
    strip_ansi,
)

pytestmark = pytest.mark.tier1


def test_f27_t1_inline_progress_renders_during_pty_download(
    runner, tdl_bin: Path, sandbox
) -> None:
    out_dir = sandbox.workdir / "dl_inline"
    out_dir.mkdir(parents=True, exist_ok=True)
    with MultiDcMockCluster() as cluster:
        seeded = seed_download_files(
            cluster,
            [(11, "sample_2m.bin", 2 * 1024 * 1024, 11)],
        )[0]
        provision_mock_session(runner, sandbox, cluster)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=0.08, times=2)

        env = make_clean_pty_env(sandbox, cluster.dc_map_env())
        with PtySession(
            [str(tdl_bin), "dl", "-u", seeded.url, "-d", str(out_dir), "--template", "{{ .FileName }}"],
            env=env,
            cwd=sandbox.workdir,
            cols=100,
            rows=24,
        ) as pty_sess:
            rc = pty_sess.wait(timeout=20.0)
            assert rc == 0
            assert pty_sess.screen.showed_cursor_cleanly is True
            assert pty_sess.slave_termios_is_canonical_echo() is True
            rendered = (
                strip_ansi(pty_sess.raw_output.decode("utf-8", errors="replace"))
                + "\n"
                + pty_sess.screen.text()
            )
            assert any(tok in rendered for tok in ("%", "KiB", "MiB", "KB", "MB", seeded.file_name))

    dest = out_dir / seeded.file_name
    assert dest.is_file()
    assert hashlib.sha256(dest.read_bytes()).hexdigest() == seeded.sha256


def test_f27_t1_stdout_json_clean_while_stderr_pty_shows_progress(
    runner, tdl_bin: Path, sandbox
) -> None:
    out_dir = sandbox.workdir / "dl_split_pty"
    out_dir.mkdir(parents=True, exist_ok=True)
    with MultiDcMockCluster() as cluster:
        seeded = seed_download_files(
            cluster,
            [(11, "split_1m.bin", 1024 * 1024, 22)],
        )[0]
        provision_mock_session(runner, sandbox, cluster)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=0.06, times=2)

        master_fd, slave_fd = pty.openpty()
        winsize = struct.pack("HHHH", 24, 100, 0, 0)
        fcntl.ioctl(slave_fd, termios.TIOCSWINSZ, winsize)
        fcntl.ioctl(master_fd, termios.TIOCSWINSZ, winsize)
        flags = fcntl.fcntl(master_fd, fcntl.F_GETFL)
        fcntl.fcntl(master_fd, fcntl.F_SETFL, flags | os.O_NONBLOCK)

        screen = VirtualScreen(cols=100, rows=24)
        stderr_raw = bytearray()
        stdout_chunks: list[bytes] = []
        env = make_clean_pty_env(sandbox, cluster.dc_map_env())
        proc: subprocess.Popen[bytes] | None = None
        try:
            proc = subprocess.Popen(
                [str(tdl_bin), "dl", "-u", seeded.url, "-d", str(out_dir), "--template", "{{ .FileName }}", "--json"],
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

            deadline = time.monotonic() + 20.0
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
        finally:
            if slave_fd >= 0:
                os.close(slave_fd)
            os.close(master_fd)
            if proc is not None and proc.stdout is not None:
                proc.stdout.close()

        assert rc == 0
        stdout_text = b"".join(stdout_chunks).decode("utf-8", errors="replace").strip()
        assert stdout_text != ""
        assert not has_ansi_csi(stdout_text)
        try:
            parsed: object = json.loads(stdout_text)
        except json.JSONDecodeError:
            parsed = [json.loads(line) for line in stdout_text.splitlines() if line.strip()]
        assert parsed is not None
        assert len(stderr_raw) > 0

    dest = out_dir / seeded.file_name
    assert dest.is_file()
    assert hashlib.sha256(dest.read_bytes()).hexdigest() == seeded.sha256


def test_f27_t1_disable_progress_ps_omits_process_stats(
    runner, tdl_bin: Path, sandbox
) -> None:
    out_dir = sandbox.workdir / "dl_no_ps"
    out_dir.mkdir(parents=True, exist_ok=True)
    with MultiDcMockCluster() as cluster:
        seeded = seed_download_files(
            cluster,
            [(11, "nops_2m.bin", 2 * 1024 * 1024, 33)],
        )[0]
        provision_mock_session(runner, sandbox, cluster)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=0.06, times=2)

        env = make_clean_pty_env(sandbox, cluster.dc_map_env())
        with PtySession(
            [
                str(tdl_bin),
                "dl",
                "--disable-progress-ps",
                "-u",
                seeded.url,
                "-d",
                str(out_dir),
                "--template",
                "{{ .FileName }}",
            ],
            env=env,
            cwd=sandbox.workdir,
            cols=100,
            rows=24,
        ) as pty_sess:
            rc = pty_sess.wait(timeout=20.0)
            assert rc == 0
            clean_text = (
                strip_ansi(pty_sess.raw_output.decode("utf-8", errors="replace"))
                + "\n"
                + pty_sess.screen.text()
            )
            for ps_tok in ("CPU:", "Memory:", "Goroutines:", "RSS:"):
                assert ps_tok not in clean_text

    dest = out_dir / seeded.file_name
    assert dest.is_file()
    assert hashlib.sha256(dest.read_bytes()).hexdigest() == seeded.sha256


def test_f27_t1_normal_vs_diagnostic_mode_separation(
    runner, tdl_bin: Path, sandbox
) -> None:
    out1 = sandbox.workdir / "dl_norm"
    out2 = sandbox.workdir / "dl_diag"
    out1.mkdir(parents=True, exist_ok=True)
    out2.mkdir(parents=True, exist_ok=True)
    with MultiDcMockCluster() as cluster:
        seeded = seed_download_files(
            cluster,
            [(11, "mode_1m.bin", 1024 * 1024, 44)],
        )[0]
        provision_mock_session(runner, sandbox, cluster)
        env = make_clean_pty_env(sandbox, cluster.dc_map_env())

        with PtySession(
            [str(tdl_bin), "dl", "-u", seeded.url, "-d", str(out1), "--template", "{{ .FileName }}"],
            env=env,
            cwd=sandbox.workdir,
            cols=100,
            rows=24,
        ) as p_norm:
            assert p_norm.wait(timeout=20.0) == 0
            norm_text = strip_ansi(p_norm.raw_output.decode("utf-8", errors="replace"))

        with PtySession(
            [str(tdl_bin), "dl", "--debug", "-u", seeded.url, "-d", str(out2), "--template", "{{ .FileName }}"],
            env=env,
            cwd=sandbox.workdir,
            cols=100,
            rows=24,
        ) as p_diag:
            assert p_diag.wait(timeout=20.0) == 0
            diag_text = strip_ansi(p_diag.raw_output.decode("utf-8", errors="replace"))

        assert "upload.getFile" not in norm_text
        assert "TRACE" not in norm_text
        assert "DEBUG" not in norm_text
        assert any(
            tok in diag_text.lower()
            for tok in ("debug", "trace", "upload.getfile", "rpc", "chunk", "latency", "ms")
        )

    assert hashlib.sha256((out1 / seeded.file_name).read_bytes()).hexdigest() == seeded.sha256
    assert hashlib.sha256((out2 / seeded.file_name).read_bytes()).hexdigest() == seeded.sha256


def test_f27_t1_upload_inline_progress_completes(
    runner, tdl_bin: Path, sandbox
) -> None:
    up_path, up_sha = write_media_file(sandbox.workdir / "upload_sample.bin", 2 * 1024 * 1024, seed=55)
    with MultiDcMockCluster() as cluster:
        provision_mock_session(runner, sandbox, cluster)
        cluster.faults.inject_stall("upload.saveFilePart", stall_seconds=0.06, times=2)

        env = make_clean_pty_env(sandbox, cluster.dc_map_env())
        with PtySession(
            [str(tdl_bin), "up", "-p", str(up_path), "-c", "testchannel"],
            env=env,
            cwd=sandbox.workdir,
            cols=100,
            rows=24,
        ) as pty_sess:
            rc = pty_sess.wait(timeout=20.0)
            assert rc == 0
            assert pty_sess.screen.showed_cursor_cleanly is True
            assert pty_sess.slave_termios_is_canonical_echo() is True
            rendered = (
                strip_ansi(pty_sess.raw_output.decode("utf-8", errors="replace"))
                + "\n"
                + pty_sess.screen.text()
            )
            assert any(tok in rendered for tok in ("%", "KiB", "MiB", "KB", "MB", "upload_sample.bin"))

        assert len(cluster.state.sent_media) >= 1
        matched = False
        for parts in cluster.state.uploaded_parts.values():
            assembled = b"".join(parts[idx] for idx in sorted(parts))
            if hashlib.sha256(assembled).hexdigest() == up_sha:
                matched = True
                break
        assert matched, "Expected uploaded parts on mock cluster to match local file SHA-256"
