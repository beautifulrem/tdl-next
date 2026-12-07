"""Tier 3 Pair 12: Fullscreen TUI (PTY) + Account Switch (`-n`) + Chats/Media Browser + CJK Width + Live Resize."""

from __future__ import annotations

import signal
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import MultiDcMockCluster
from harness.pty_driver import PtySession
from helpers_cluster import bootstrap_authenticated_cluster
from helpers_media import part_files
from helpers_pty import make_clean_pty_env, seed_download_files, wait_for_cluster_rpc
from helpers_state import wait_chunks_committed

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier3


def test_t3_tui_ns_flag_transfers_view_and_sigterm_raw_mode_restore(
    runner: TdlRunner,
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    """`tdl -n work tui` loads interrupted namespace task and restores raw mode on SIGTERM."""
    out_dir = sandbox.workdir / "work_tui_dl"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        seeded = seed_download_files(
            cluster, [(11, "tui_work_resume.bin", 2 * 1024 * 1024, 403)]
        )[0]
        bootstrap_authenticated_cluster(runner, cluster, ns="work")

        cluster.faults.inject_stall("upload.getFile", stall_seconds=10.0, times=4)
        proc = runner.spawn(
            ["-n", "work", "dl", "-u", seeded.url, "-t", "1", "-d", str(out_dir)],
            env=cluster.dc_map_env(),
        )
        assert wait_for_cluster_rpc(cluster, "upload.getFile", timeout=10.0)
        wait_chunks_committed(sandbox, out_dir, min_bytes=0)
        runner.kill_and_collect(proc, sig=signal.SIGKILL, timeout=5.0)
        assert part_files(out_dir)
        cluster.faults.clear()

        env = make_clean_pty_env(sandbox, cluster.dc_map_env())
        with PtySession(
            [str(tdl_bin), "-n", "work", "tui"],
            env=env,
            cwd=sandbox.workdir,
            cols=100,
            rows=30,
        ) as pty_sess:
            pty_sess.read_until("ns:work", timeout=10.0, on_screen=True)
            assert pty_sess.screen.alt_screen_active is True
            pty_sess.drain(idle_ms=150.0, max_s=1.0)
            frames = [pty_sess.screen.text()]
            for _ in range(4):
                pty_sess.send_key("Tab")
                pty_sess.drain(idle_ms=140.0, max_s=0.8)
                frames.append(pty_sess.screen.text())
            assert all("panicked at" not in frame for frame in frames)
            assert any("tui_work_resume.bin" in frame for frame in frames), (
                "Expected interrupted 'work' download to render in TUI:\n"
                + "\n---\n".join(frames[:2])
            )

            pty_sess.signal(signal.SIGTERM)
            rc = pty_sess.wait(timeout=5.0)
            assert rc == 143, f"Expected SIGTERM exit 143, got {rc}"
            assert pty_sess.screen.exited_alt_screen_cleanly is True
            assert pty_sess.screen.showed_cursor_cleanly is True
            assert pty_sess.slave_termios_is_canonical_echo() is True
