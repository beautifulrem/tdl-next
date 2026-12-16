"""Tier 4 Scenario 09: Fullscreen TUI live workflow in PTY with CJK titles, 6 views, and live resize."""

from __future__ import annotations

from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import MultiDcMockCluster
from helpers_pty import (
    assert_tui_clean_exit,
    assert_tui_frame,
    assert_tui_tab_cycle,
    make_clean_pty_env,
    open_tui,
    seed_download_files,
    seed_m4_channels,
    seed_tui_transfers,
)

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier4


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
        seed_download_files(
            cluster,
            [(21, "中文媒體_テスト.bin", 64 * 1024, 903)],
            chat_id=2002,
            username="cjkchannel",
        )
        seed_tui_transfers(runner, cluster, dl_dir, seed=901)
        env = make_clean_pty_env(sandbox, cluster.dc_map_env())
        with open_tui(tdl_bin, sandbox, env) as pty_sess:
            assert pty_sess.screen.alt_screen_active is True
            assert pty_sess.screen.cursor_visible is False
            assert_tui_tab_cycle(pty_sess)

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
            assert_tui_frame(pty_sess)

            # Live terminal resize narrow -> wide while navigating.
            for cols, rows, key in ((48, 20, "j"), (120, 34, "Tab")):
                pty_sess.resize(cols, rows)
                pty_sess.drain(idle_ms=150.0, max_s=1.0)
                pty_sess.send_key(key)
                pty_sess.drain(idle_ms=150.0, max_s=1.0)
                assert_tui_frame(pty_sess)

            assert_tui_clean_exit(pty_sess, key="q", timeout=5.0)
            raw_text = pty_sess.raw_output.decode("utf-8", errors="replace")
            assert "panicked at" not in raw_text
            assert "underflow" not in raw_text.lower()
            assert "overflow" not in raw_text.lower()
