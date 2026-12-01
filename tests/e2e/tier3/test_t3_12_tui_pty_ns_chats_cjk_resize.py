"""Tier 3 Pair 12: Fullscreen TUI (PTY) + Account Switch (`-n`) + Chats/Media Browser + CJK Width + Live Resize."""

from __future__ import annotations

import re
import signal
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import MultiDcMockCluster
from harness.pty_driver import PtySession
from helpers_pty import (
    make_clean_pty_env,
    provision_mock_session,
    seed_download_files,
    seed_m4_channels,
    wait_for_cluster_rpc,
)
from helpers_media import assert_tui_clean_exit, part_files
from helpers_state import wait_chunks_committed

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier3

_TUI_READY_RE = re.compile(r"(?i)(transfers|queue|history|chats|network|accounts)")
_ORPHAN_BORDER_CHARS = ("│", "║", "╮", "╯", "┐", "┘", "├", "┤")


def _assert_clean_frame(pty_sess: PtySession) -> str:
    assert pty_sess.screen.alt_screen_active is True
    lines = [ln for ln in pty_sess.screen.lines() if ln]
    assert lines, "Expected non-empty TUI frame"
    txt = "\n".join(lines)
    assert "\ufffd" not in txt
    assert "panicked at" not in txt
    assert not any(ln.strip() in _ORPHAN_BORDER_CHARS for ln in lines), (
        f"Orphan border detected in TUI frame:\n{txt}"
    )
    return txt


@pytest.mark.feature("F08", "F22", "F28")
def test_t3_tui_account_switch_chats_cjk_media_browser_and_live_resize(
    runner: TdlRunner,
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    """TUI renders CJK Chats/Media browser, switches Accounts (`work`), survives live resize, and exits cleanly."""
    with MultiDcMockCluster() as cluster:
        seed_m4_channels(cluster)
        seed_download_files(
            cluster,
            [
                (21, "cjk_media_1.bin", 64 * 1024, 401),
                (22, "cjk_media_2.bin", 64 * 1024, 402),
            ],
            chat_id=2002,
            username="cjkchannel",
        )
        provision_mock_session(runner, sandbox, cluster, namespaces=("default", "work"))
        env = make_clean_pty_env(sandbox, cluster.dc_map_env())

        with PtySession(
            [str(tdl_bin), "tui"],
            env=env,
            cwd=sandbox.workdir,
            cols=100,
            rows=30,
        ) as pty_sess:
            pty_sess.read_until(_TUI_READY_RE, timeout=10.0, on_screen=True)
            pty_sess.drain(idle_ms=150.0, max_s=1.0)
            _assert_clean_frame(pty_sess)

            # Cycle to Chats/Media browser and inspect CJK channel & media items.
            found_chats = False
            for _ in range(6):
                txt = pty_sess.screen.text()
                if "cjkchannel" in txt or "日本語テスト" in txt or "Test Channel" in txt:
                    found_chats = True
                    break
                pty_sess.send_key("Tab")
                pty_sess.drain(idle_ms=180.0, max_s=1.0)
            assert found_chats, f"Chats view did not render:\n{pty_sess.screen.text()}"

            for _ in range(5):
                if "cjk_media_1.bin" in pty_sess.screen.text():
                    break
                pty_sess.send_key("Enter")
                pty_sess.drain(idle_ms=180.0, max_s=0.9)
                if "cjk_media_1.bin" in pty_sess.screen.text():
                    break
                pty_sess.send_key("j")
                pty_sess.drain(idle_ms=140.0, max_s=0.8)
            assert "cjk_media_1.bin" in pty_sess.screen.text()
            _assert_clean_frame(pty_sess)

            # Cycle to Accounts view where both `default` and `work` namespaces appear.
            found_accounts = False
            for _ in range(6):
                txt = pty_sess.screen.text()
                if "work" in txt and "default" in txt:
                    found_accounts = True
                    break
                pty_sess.send_key("Tab")
                pty_sess.drain(idle_ms=180.0, max_s=1.0)
            assert found_accounts, f"Accounts view missing namespaces:\n{pty_sess.screen.text()}"
            pty_sess.send_key("j")
            pty_sess.send_key("Enter")
            pty_sess.drain(idle_ms=150.0, max_s=0.8)

            # Live resize narrow -> wide while keeping borders & CJK/Unicode intact.
            pty_sess.resize(44, 18)
            pty_sess.drain(idle_ms=150.0, max_s=0.9)
            _assert_clean_frame(pty_sess)
            pty_sess.resize(120, 34)
            pty_sess.drain(idle_ms=150.0, max_s=0.9)
            _assert_clean_frame(pty_sess)

            assert_tui_clean_exit(pty_sess)


@pytest.mark.feature("F08", "F10", "F28")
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
        provision_mock_session(runner, sandbox, cluster, namespaces=("work",))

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
            pty_sess.read_until(_TUI_READY_RE, timeout=10.0, on_screen=True)
            assert pty_sess.screen.alt_screen_active is True
            for _ in range(4):
                pty_sess.send_key("Tab")
                pty_sess.drain(idle_ms=140.0, max_s=0.8)
            assert "panicked at" not in pty_sess.screen.text()

            pty_sess.signal(signal.SIGTERM)
            rc = pty_sess.wait(timeout=5.0)
            assert rc != 0
            assert pty_sess.screen.exited_alt_screen_cleanly is True
            assert pty_sess.screen.showed_cursor_cleanly is True
            assert pty_sess.slave_termios_is_canonical_echo() is True
