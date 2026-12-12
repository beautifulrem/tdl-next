"""Tier 4 Scenario 09: Fullscreen TUI live workflow in PTY with CJK titles, 6 views, and live resize."""

from __future__ import annotations

import re
import signal
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import MultiDcMockCluster
from harness.pty_driver import PtySession
from helpers_cluster import bootstrap_authenticated_cluster
from helpers_media import assert_tui_clean_exit, part_files
from helpers_pty import (
    make_clean_pty_env,
    seed_download_files,
    seed_m4_channels,
    wait_for_cluster_rpc,
)
from helpers_state import wait_chunks_committed

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier4

_TUI_READY_RE = re.compile(r"(?i)(transfers|queue|history|chats|network|accounts)")
_VIEW_KEYWORDS = ("transfers", "queue", "history", "chats", "network", "accounts")
_ORPHAN_BORDER_CHARS = ("│", "║", "╮", "╯", "┐", "┘", "├", "┤")


def _assert_frame_intact(pty_sess: PtySession) -> list[str]:
    assert pty_sess.screen.alt_screen_active is True
    lines = pty_sess.screen.lines()
    non_empty = [ln for ln in lines if ln]
    assert non_empty, "Expected non-empty TUI frame"
    txt = "\n".join(non_empty)
    assert "\ufffd" not in txt
    assert "panicked at" not in txt
    assert not any(ln.strip() in _ORPHAN_BORDER_CHARS for ln in non_empty)
    assert any(kw in ln.lower() for ln in non_empty for kw in _VIEW_KEYWORDS)
    return lines


def test_t4_s09_fullscreen_tui_pty_6_views_cjk_media_live_resize_and_clean_exit(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """E2E S09: Launch TUI in PTY -> inspect all 6 views -> CJK Chats/Media -> live resize -> clean exit."""
    dl_dir = sandbox.workdir / "s09_dl"
    dl_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        seed_m4_channels(cluster)
        seeded = seed_download_files(
            cluster,
            [
                (11, "history_done.bin", 64 * 1024, 901),
                (12, "queued_resume.bin", 2 * 1024 * 1024, 902),
            ],
        )
        seed_download_files(
            cluster,
            [(21, "中文媒體_テスト.bin", 64 * 1024, 903)],
            chat_id=2002,
            username="cjkchannel",
        )
        for ns in ("default", "work"):
            bootstrap_authenticated_cluster(runner, cluster, ns=ns)

        # Populate History with a completed transfer.
        runner.run(
            ["dl", "-u", seeded[0].url, "-d", str(dl_dir)],
            env=cluster.dc_map_env(),
            check=True,
        )

        # Populate Queue/Transfers with an interrupted resumable transfer.
        cluster.state.audit_log.clear()
        cluster.faults.inject_stall("upload.getFile", stall_seconds=12.0, times=4)
        proc = runner.spawn(
            ["dl", "-u", seeded[1].url, "-d", str(dl_dir)],
            env=cluster.dc_map_env(),
        )
        assert wait_for_cluster_rpc(cluster, "upload.getFile", timeout=10.0)
        wait_chunks_committed(sandbox, dl_dir, min_bytes=0)
        runner.kill_and_collect(proc, sig=signal.SIGKILL, timeout=5.0)
        assert part_files(dl_dir)
        cluster.faults.clear()

        env = make_clean_pty_env(sandbox, cluster.dc_map_env())
        with PtySession(
            [str(tdl_bin), "tui"],
            env=env,
            cwd=sandbox.workdir,
            cols=100,
            rows=30,
        ) as pty_sess:
            pty_sess.read_until(_TUI_READY_RE, timeout=10.0, on_screen=True)
            assert pty_sess.screen.alt_screen_active is True
            assert pty_sess.screen.cursor_visible is False
            pty_sess.drain(idle_ms=150.0, max_s=1.0)

            frames: list[str] = ["\n".join(_assert_frame_intact(pty_sess))]
            for _ in range(5):
                pty_sess.send_key("Tab")
                pty_sess.drain(idle_ms=180.0, max_s=1.2)
                frames.append("\n".join(_assert_frame_intact(pty_sess)))

            combined_lower = "\n".join(frames).lower()
            assert "queued_resume.bin" in combined_lower, (
                f"Expected interrupted resumable task in TUI views:\n{combined_lower}"
            )
            for view_name in _VIEW_KEYWORDS:
                assert view_name in combined_lower, (
                    f"Missing view {view_name!r} during Tab cycle"
                )
            assert len(set(frames)) >= 6, (
                f"Expected 6 distinct view frames, got {len(set(frames))}"
            )

            # Navigate to Chats view and verify CJK channel & media titles render cleanly.
            found_chats = False
            for _ in range(6):
                txt = pty_sess.screen.text()
                if (
                    "日本語テスト" in txt
                    or "cjkchannel" in txt
                    or "Test Channel" in txt
                ):
                    found_chats = True
                    break
                pty_sess.send_key("Tab")
                pty_sess.drain(idle_ms=180.0, max_s=1.0)
            assert found_chats, (
                f"Chats view missing seeded CJK channels:\n{pty_sess.screen.text()}"
            )

            for _ in range(5):
                if "中文媒體_テスト.bin" in pty_sess.screen.text():
                    break
                pty_sess.send_key("Enter")
                pty_sess.drain(idle_ms=180.0, max_s=0.9)
                if "中文媒體_テスト.bin" in pty_sess.screen.text():
                    break
                pty_sess.send_key("j")
                pty_sess.drain(idle_ms=150.0, max_s=0.7)
            assert "中文媒體_テスト.bin" in pty_sess.screen.text(), (
                f"Expected CJK media item in Chats/Media view:\n{pty_sess.screen.text()}"
            )
            _assert_frame_intact(pty_sess)

            # Live terminal resize narrow -> wide while navigating.
            for cols, rows, key in ((48, 20, "j"), (120, 34, "Tab")):
                pty_sess.resize(cols, rows)
                pty_sess.drain(idle_ms=150.0, max_s=1.0)
                pty_sess.send_key(key)
                pty_sess.drain(idle_ms=150.0, max_s=1.0)
                _assert_frame_intact(pty_sess)

            assert_tui_clean_exit(pty_sess, key="q", timeout=5.0)
            raw_text = pty_sess.raw_output.decode("utf-8", errors="replace")
            assert "panicked at" not in raw_text
            assert "underflow" not in raw_text.lower()
            assert "overflow" not in raw_text.lower()
