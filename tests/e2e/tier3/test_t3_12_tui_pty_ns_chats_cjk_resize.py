"""Tier 3. Interrupted namespace download, CJK layout, live resize and terminal restore."""

from __future__ import annotations

import signal
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import MultiDcMockCluster
from harness.pty_driver import PtySession
from helpers_cluster import bootstrap_authenticated_cluster
from helpers_pty import assert_tui_frame, make_clean_pty_env, seed_download_files
from helpers_state import interrupt_download_after_commit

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
            cluster, [(11, "恢复_work.bin", 2 * 1024 * 1024, 403)]
        )[0]
        bootstrap_authenticated_cluster(runner, cluster, ns="work")

        interrupt_download_after_commit(
            runner,
            cluster,
            ["-n", "work", "dl", "-u", seeded.url, "-t", "1", "-d", str(out_dir)],
            cluster.dc_map_env(),
            out_dir,
        )

        env = make_clean_pty_env(sandbox, cluster.dc_map_env())
        with PtySession(
            [str(tdl_bin), "-n", "work", "tui"],
            env=env,
            cwd=sandbox.workdir,
            cols=100,
            rows=30,
        ) as pty_sess:
            assert_tui_frame(pty_sess, ready="ns:work")
            for cols, rows, ready in (
                (56, 16, seeded.file_name),
                (120, 34, "╭ History"),
                (80, 24, "╭ Chats"),
                (100, 30, "Throughput"),
            ):
                pty_sess.resize(cols, rows)
                pty_sess.send_key("Tab")
                assert_tui_frame(pty_sess, ready=ready)

            pty_sess.signal(signal.SIGTERM)
            rc = pty_sess.wait(timeout=5.0)
            assert rc == 143, f"Expected SIGTERM exit 143, got {rc}"
            assert pty_sess.screen.exited_alt_screen_cleanly is True
            assert pty_sess.screen.showed_cursor_cleanly is True
            assert pty_sess.slave_termios_is_canonical_echo() is True
