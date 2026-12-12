from __future__ import annotations

import hashlib
import re
import signal
from pathlib import Path

import pytest

from harness.mock_dc_client import MultiDcMockCluster
from harness.pty_driver import PtySession
from helpers_cluster import bootstrap_authenticated_cluster
from helpers_pty import (
    has_inline_redraw_ansi,
    make_clean_pty_env,
    seed_download_files,
    strip_ansi,
    wait_for_cluster_rpc,
)

pytestmark = pytest.mark.tier2


def test_f27_t2_non_tty_pipe_suppresses_inline_ansi_redraw(runner, sandbox) -> None:
    out_dir = sandbox.workdir / "dl_pipe"
    out_dir.mkdir(parents=True, exist_ok=True)
    with MultiDcMockCluster() as cluster:
        seeded = seed_download_files(
            cluster,
            [(11, "pipe_2m.bin", 2 * 1024 * 1024, 61)],
        )[0]
        bootstrap_authenticated_cluster(runner, cluster)

        res = runner.run(
            [
                "dl",
                "-u",
                seeded.url,
                "-d",
                str(out_dir),
                "--template",
                "{{ .FileName }}",
            ],
            input_text="",
            env=cluster.dc_map_env(),
            timeout=20.0,
        ).assert_ok()

        assert not has_inline_redraw_ansi(res.stdout)
        assert not has_inline_redraw_ansi(res.stderr)
        assert res.stderr.count("\r") < 5

    dest = out_dir / seeded.file_name
    assert dest.is_file()
    assert hashlib.sha256(dest.read_bytes()).hexdigest() == seeded.sha256


def test_f27_t2_ultra_narrow_terminal_20_and_30_cols_no_underflow_panic(
    runner, tdl_bin: Path, sandbox
) -> None:
    with MultiDcMockCluster() as cluster:
        seeded = seed_download_files(
            cluster,
            [(11, "narrow_2m.bin", 2 * 1024 * 1024, 62)],
        )[0]
        bootstrap_authenticated_cluster(runner, cluster)
        env = make_clean_pty_env(sandbox, cluster.dc_map_env())

        for cols in (20, 30):
            out_dir = sandbox.workdir / f"dl_cols_{cols}"
            out_dir.mkdir(parents=True, exist_ok=True)
            cluster.faults.inject_stall("upload.getFile", stall_seconds=0.05, times=2)
            with PtySession(
                [
                    str(tdl_bin),
                    "dl",
                    "-u",
                    seeded.url,
                    "-d",
                    str(out_dir),
                    "--template",
                    "{{ .FileName }}",
                ],
                env=env,
                cwd=sandbox.workdir,
                cols=cols,
                rows=12,
            ) as pty_sess:
                rc = pty_sess.wait(timeout=20.0)
                raw_text = pty_sess.raw_output.decode("utf-8", errors="replace")
                screen_text = pty_sess.screen.text()
                non_empty_lines = [line for line in pty_sess.screen.lines() if line]
                assert rc == 0
                assert "panicked at" not in raw_text
                assert "underflow" not in raw_text.lower()
                assert "overflow" not in raw_text.lower()
                assert "\ufffd" not in raw_text
                assert "\ufffd" not in screen_text
                assert 1 <= len(non_empty_lines) <= 8
                assert raw_text.count("\n") < 100
                rendered = strip_ansi(raw_text) + "\n" + screen_text
                assert any(
                    tok in rendered for tok in ("%", "KiB", "MiB", "KB", "MB", "narrow")
                )
                assert pty_sess.screen.showed_cursor_cleanly is True
                assert pty_sess.slave_termios_is_canonical_echo() is True

            dest = out_dir / seeded.file_name
            assert dest.is_file()
            assert hashlib.sha256(dest.read_bytes()).hexdigest() == seeded.sha256


def test_f27_t2_high_concurrency_bounded_rendering(
    runner, tdl_bin: Path, sandbox
) -> None:
    out_dir = sandbox.workdir / "dl_batch_20"
    out_dir.mkdir(parents=True, exist_ok=True)
    specs = [(11 + i, f"batch_{i:02d}.bin", 256 * 1024, 100 + i) for i in range(20)]
    with MultiDcMockCluster() as cluster:
        seeded_files = seed_download_files(cluster, specs)
        bootstrap_authenticated_cluster(runner, cluster)

        args = [
            "dl",
            "-l",
            "8",
            "-t",
            "4",
            "-d",
            str(out_dir),
            "--template",
            "{{ .FileName }}",
        ]
        for sf in seeded_files:
            args.extend(["-u", sf.url])

        env = make_clean_pty_env(sandbox, cluster.dc_map_env())
        with PtySession(
            [str(tdl_bin), *args],
            env=env,
            cwd=sandbox.workdir,
            cols=90,
            rows=28,
        ) as pty_sess:
            rc = pty_sess.wait(timeout=30.0)
            raw_text = pty_sess.raw_output.decode("utf-8", errors="replace")
            screen_text = pty_sess.screen.text()
            non_empty_lines = [line for line in pty_sess.screen.lines() if line]
            assert rc == 0
            assert "panicked at" not in raw_text
            assert "underflow" not in raw_text.lower()
            assert "overflow" not in raw_text.lower()
            assert 1 <= len(non_empty_lines) <= 23
            assert raw_text.count("\n") < 120
            rendered = strip_ansi(raw_text) + "\n" + screen_text
            assert any(
                tok in rendered for tok in ("%", "KiB", "MiB", "KB", "MB", "batch_")
            )
            assert pty_sess.screen.showed_cursor_cleanly is True

    for sf in seeded_files:
        dest = out_dir / sf.file_name
        assert dest.is_file(), f"Missing downloaded file {sf.file_name}"
        assert hashlib.sha256(dest.read_bytes()).hexdigest() == sf.sha256


def test_f27_t2_live_terminal_resize_mid_transfer(
    runner, tdl_bin: Path, sandbox
) -> None:
    out_dir = sandbox.workdir / "dl_resize"
    out_dir.mkdir(parents=True, exist_ok=True)
    with MultiDcMockCluster() as cluster:
        seeded = seed_download_files(
            cluster,
            [(11, "resize_3m.bin", 3 * 1024 * 1024, 63)],
        )[0]
        bootstrap_authenticated_cluster(runner, cluster)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=0.15, times=4)

        env = make_clean_pty_env(sandbox, cluster.dc_map_env())
        with PtySession(
            [
                str(tdl_bin),
                "dl",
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
            pty_sess.read_until(
                re.compile(
                    r"(\d+%|KiB|MiB|KB|MB|" + re.escape(seeded.file_name) + r")"
                ),
                timeout=10.0,
            )
            pty_sess.resize(32, 10)
            pty_sess.drain(idle_ms=100.0, max_s=0.3)
            pty_sess.resize(120, 30)
            rc = pty_sess.wait(timeout=20.0)
            raw_text = pty_sess.raw_output.decode("utf-8", errors="replace")
            assert rc == 0
            assert "panicked at" not in raw_text
            assert pty_sess.screen.showed_cursor_cleanly is True
            assert pty_sess.slave_termios_is_canonical_echo() is True

    dest = out_dir / seeded.file_name
    assert dest.is_file()
    assert hashlib.sha256(dest.read_bytes()).hexdigest() == seeded.sha256


def test_f27_t2_sigint_and_error_mid_progress_restore_terminal(
    runner, tdl_bin: Path, sandbox
) -> None:
    out_dir = sandbox.workdir / "dl_sigint_pty"
    out_dir.mkdir(parents=True, exist_ok=True)
    with MultiDcMockCluster() as cluster:
        seeded = seed_download_files(
            cluster,
            [(11, "sigint_2m.bin", 2 * 1024 * 1024, 64)],
        )[0]
        bootstrap_authenticated_cluster(runner, cluster)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=30.0, times=5)

        env = make_clean_pty_env(sandbox, cluster.dc_map_env())
        with PtySession(
            [str(tdl_bin), "dl", "-u", seeded.url, "-d", str(out_dir)],
            env=env,
            cwd=sandbox.workdir,
            cols=80,
            rows=24,
        ) as pty_sess:
            assert wait_for_cluster_rpc(
                cluster, "upload.getFile", pty_sess=pty_sess, timeout=10.0
            )
            pty_sess.signal(signal.SIGINT)
            rc = pty_sess.wait(timeout=5.0)
            assert rc == 130
            assert pty_sess.screen.showed_cursor_cleanly is True
            assert pty_sess.slave_termios_is_canonical_echo() is True


def test_f27_t2_cjk_filename_in_inline_progress(runner, tdl_bin: Path, sandbox) -> None:
    out_dir = sandbox.workdir / "dl_cjk"
    out_dir.mkdir(parents=True, exist_ok=True)
    cjk_name = "测试文档_日本語_進度條.bin"
    with MultiDcMockCluster() as cluster:
        seeded = seed_download_files(
            cluster,
            [(11, cjk_name, 1024 * 1024, 65)],
        )[0]
        bootstrap_authenticated_cluster(runner, cluster)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=0.06, times=2)

        env = make_clean_pty_env(sandbox, cluster.dc_map_env())
        with PtySession(
            [
                str(tdl_bin),
                "dl",
                "-u",
                seeded.url,
                "-d",
                str(out_dir),
                "--template",
                "{{ .FileName }}",
            ],
            env=env,
            cwd=sandbox.workdir,
            cols=50,
            rows=16,
        ) as pty_sess:
            rc = pty_sess.wait(timeout=20.0)
            raw_text = pty_sess.raw_output.decode("utf-8", errors="replace")
            screen_text = pty_sess.screen.text()
            non_empty_lines = [line for line in pty_sess.screen.lines() if line]
            assert rc == 0
            assert "panicked at" not in raw_text
            assert "underflow" not in raw_text.lower()
            assert "overflow" not in raw_text.lower()
            assert "\ufffd" not in raw_text
            assert "\ufffd" not in screen_text
            assert 1 <= len(non_empty_lines) <= 6
            rendered = strip_ansi(raw_text) + "\n" + screen_text
            assert any(tok in rendered for tok in ("%", "KiB", "MiB", "KB", "MB"))
            assert any(
                "测试" in line for line in non_empty_lines
            ) or "测试" in strip_ansi(raw_text), (
                f"Expected intact CJK filename or prefix in rendered output:\n{rendered}"
            )
            assert pty_sess.screen.showed_cursor_cleanly is True

    dest = out_dir / cjk_name
    assert dest.is_file()
    assert hashlib.sha256(dest.read_bytes()).hexdigest() == seeded.sha256
