from __future__ import annotations

import re
import signal
from pathlib import Path

import pytest

from harness.mock_dc_client import MockUpdateServer, MultiDcMockCluster
from harness.pty_driver import PtySession
from helpers_cluster import bootstrap_authenticated_cluster, copy_tdl_to_sandbox
from helpers_media import part_files
from helpers_pty import (
    make_clean_pty_env,
    seed_download_files,
    seed_m4_channels,
    sgr_mouse_click,
    sgr_mouse_scroll,
    wait_for_cluster_rpc,
)
from helpers_state import wait_chunks_committed
from helpers_update import notice_env, request_paths

pytestmark = pytest.mark.tier1

_TUI_READY_RE = re.compile(r"(?i)(transfers|queue|history|chats|network|accounts)")


def test_f28_t1_launch_alt_screen_and_clean_quit(
    runner, tdl_bin: Path, sandbox
) -> None:
    with MultiDcMockCluster() as cluster:
        bootstrap_authenticated_cluster(runner, cluster)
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

            pty_sess.send_key("q")
            rc = pty_sess.wait(timeout=5.0)
            assert rc == 0
            assert pty_sess.screen.exited_alt_screen_cleanly is True
            assert pty_sess.screen.showed_cursor_cleanly is True
            assert pty_sess.slave_termios_is_canonical_echo() is True


def test_f28_t1_switch_across_all_6_views(runner, tdl_bin: Path, sandbox) -> None:
    out_dir = sandbox.workdir / "tui_views_dl"
    out_dir.mkdir(parents=True, exist_ok=True)
    with MultiDcMockCluster() as cluster:
        seed_m4_channels(cluster)
        seeded = seed_download_files(
            cluster,
            [
                (11, "history_done.bin", 64 * 1024, 81),
                (12, "queued_resume.bin", 2 * 1024 * 1024, 82),
            ],
        )
        for ns in ("default", "work"):
            bootstrap_authenticated_cluster(runner, cluster, ns=ns)
        # Seed History with a completed download
        runner.run(
            ["dl", "-u", seeded[0].url, "-d", str(out_dir)],
            env=cluster.dc_map_env(),
        ).assert_ok()

        # Seed Queue/Transfers with an interrupted resumable download
        cluster.state.audit_log.clear()
        cluster.faults.inject_stall("upload.getFile", stall_seconds=15.0, times=4)
        proc = runner.spawn(
            ["dl", "-u", seeded[1].url, "-d", str(out_dir)],
            env=cluster.dc_map_env(),
        )
        assert wait_for_cluster_rpc(cluster, "upload.getFile", timeout=10.0)
        wait_chunks_committed(sandbox, out_dir, min_bytes=0)
        runner.kill_and_collect(proc, sig=signal.SIGKILL, timeout=5.0)
        assert part_files(out_dir)
        cluster.faults.clear()

        env = make_clean_pty_env(sandbox, cluster.dc_map_env())
        with PtySession(
            [str(tdl_bin), "tui"],
            env=env,
            cwd=sandbox.workdir,
            cols=110,
            rows=32,
        ) as pty_sess:
            pty_sess.read_until(_TUI_READY_RE, timeout=10.0, on_screen=True)
            assert pty_sess.screen.alt_screen_active is True
            pty_sess.drain(idle_ms=150.0, max_s=1.0)
            frames: list[str] = [pty_sess.screen.text()]

            for _ in range(5):
                pty_sess.send_key("Tab")
                pty_sess.drain(idle_ms=180.0, max_s=1.2)
                frames.append(pty_sess.screen.text())

            combined_lower = "\n".join(frames).lower()
            assert "queued_resume.bin" in combined_lower, (
                f"Expected interrupted resumable task in TUI views:\n{combined_lower}"
            )
            for view_name in (
                "transfers",
                "queue",
                "history",
                "chats",
                "network",
                "accounts",
            ):
                assert view_name in combined_lower, (
                    f"Expected view {view_name!r} to render during Tab cycling"
                )
            assert len(set(frames)) >= 6, (
                f"Expected 6 distinct view frames, got {len(set(frames))}"
            )

            pty_sess.send_key("q")
            rc = pty_sess.wait(timeout=5.0)
            assert rc == 0
            assert pty_sess.screen.exited_alt_screen_cleanly is True
            assert pty_sess.screen.showed_cursor_cleanly is True
            assert pty_sess.slave_termios_is_canonical_echo() is True


def test_f28_t1_vim_and_arrow_key_navigation(runner, tdl_bin: Path, sandbox) -> None:
    with MultiDcMockCluster() as cluster:
        seed_m4_channels(cluster)
        seed_download_files(
            cluster,
            [
                (11, "nav_a.bin", 32 * 1024, 91),
                (12, "nav_b.bin", 32 * 1024, 92),
                (13, "nav_c.bin", 32 * 1024, 93),
            ],
        )
        bootstrap_authenticated_cluster(runner, cluster)

        env = make_clean_pty_env(sandbox, cluster.dc_map_env())
        with PtySession(
            [str(tdl_bin), "tui"],
            env=env,
            cwd=sandbox.workdir,
            cols=100,
            rows=30,
        ) as pty_sess:
            pty_sess.read_until(_TUI_READY_RE, timeout=10.0, on_screen=True)
            for key in ("j", "k", "Down", "Up", "l", "h", "Right", "Left", "Enter"):
                pty_sess.send_key(key)
                pty_sess.drain(idle_ms=80.0, max_s=0.4)

            assert "panicked at" not in pty_sess.screen.text()
            assert pty_sess.screen.alt_screen_active is True
            pty_sess.send_key("q")
            rc = pty_sess.wait(timeout=5.0)
            assert rc == 0
            assert pty_sess.screen.exited_alt_screen_cleanly is True
            assert pty_sess.slave_termios_is_canonical_echo() is True


def test_f28_t1_help_overlay_open_and_dismiss(runner, tdl_bin: Path, sandbox) -> None:
    with MultiDcMockCluster() as cluster:
        bootstrap_authenticated_cluster(runner, cluster)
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
            pty_sess.drain(idle_ms=150.0, max_s=1.0)
            before = pty_sess.screen.text()

            pty_sess.send_key("?")
            pty_sess.read_until(
                re.compile(r"(?i)(keyboard|close help|switch view)"),
                timeout=5.0,
                on_screen=True,
            )
            during_help = pty_sess.screen.text()
            assert during_help != before

            pty_sess.send_key("Esc")
            pty_sess.drain(idle_ms=150.0, max_s=1.0)
            assert pty_sess.screen.alt_screen_active is True
            pty_sess.send_key("q")
            rc = pty_sess.wait(timeout=5.0)
            assert rc == 0
            assert pty_sess.screen.exited_alt_screen_cleanly is True
            assert pty_sess.slave_termios_is_canonical_echo() is True


def test_f28_t1_mouse_click_and_scroll_support(runner, tdl_bin: Path, sandbox) -> None:
    with MultiDcMockCluster() as cluster:
        seed_m4_channels(cluster)
        bootstrap_authenticated_cluster(runner, cluster)
        env = make_clean_pty_env(sandbox, cluster.dc_map_env())
        with PtySession(
            [str(tdl_bin), "tui"],
            env=env,
            cwd=sandbox.workdir,
            cols=100,
            rows=30,
        ) as pty_sess:
            pty_sess.read_until(_TUI_READY_RE, timeout=10.0, on_screen=True)
            # Row 1 (0-based y=0) is the tab bar; col 18 hits the " 2 Queue " tab at width=100.
            pty_sess.send(sgr_mouse_click(18, 1))
            pty_sess.read_until(
                re.compile(r"No unfinished tasks"), timeout=5.0, on_screen=True
            )
            pty_sess.send(sgr_mouse_scroll(20, 10, down=True))
            pty_sess.drain(idle_ms=120.0, max_s=0.6)

            screen_text = pty_sess.screen.text()
            assert "[<0;" not in screen_text
            assert "[<65;" not in screen_text
            assert pty_sess.screen.alt_screen_active is True

            pty_sess.send_key("q")
            rc = pty_sess.wait(timeout=5.0)
            assert rc == 0
            assert "panicked at" not in pty_sess.raw_output.decode(
                "utf-8", errors="replace"
            )
            assert pty_sess.screen.exited_alt_screen_cleanly is True
            assert pty_sess.slave_termios_is_canonical_echo() is True


def test_f28_t1_chats_media_browser_lazy_load(runner, tdl_bin: Path, sandbox) -> None:
    with MultiDcMockCluster() as cluster:
        seed_m4_channels(cluster)
        seed_download_files(
            cluster,
            [
                (21, "cjk_media_1.bin", 64 * 1024, 95),
                (22, "cjk_media_2.bin", 64 * 1024, 96),
            ],
            chat_id=2002,
            username="cjkchannel",
        )
        bootstrap_authenticated_cluster(runner, cluster)

        env = make_clean_pty_env(sandbox, cluster.dc_map_env())
        with PtySession(
            [str(tdl_bin), "tui"],
            env=env,
            cwd=sandbox.workdir,
            cols=110,
            rows=32,
        ) as pty_sess:
            pty_sess.read_until(_TUI_READY_RE, timeout=10.0, on_screen=True)
            # Cycle tabs until Chats / Media Browser shows seeded channels
            found_chats = False
            for _ in range(6):
                txt = pty_sess.screen.text()
                if (
                    "Test Channel" in txt
                    or "Forum Topic Channel" in txt
                    or "cjkchannel" in txt
                ):
                    found_chats = True
                    break
                pty_sess.send_key("Tab")
                pty_sess.drain(idle_ms=200.0, max_s=1.2)
            assert found_chats, (
                f"Chats view did not render seeded channels:\n{pty_sess.screen.text()}"
            )

            # Navigate to channel 2002 and open its media list lazily
            for _ in range(5):
                if "cjk_media_1.bin" in pty_sess.screen.text():
                    break
                pty_sess.send_key("Enter")
                pty_sess.drain(idle_ms=200.0, max_s=1.0)
                if "cjk_media_1.bin" in pty_sess.screen.text():
                    break
                pty_sess.send_key("j")
                pty_sess.drain(idle_ms=150.0, max_s=0.8)

            assert "cjk_media_1.bin" in pty_sess.screen.text()
            assert pty_sess.screen.alt_screen_active is True

            pty_sess.send_key("q")
            rc = pty_sess.wait(timeout=5.0)
            assert rc == 0
            assert pty_sess.screen.exited_alt_screen_cleanly is True
            assert pty_sess.slave_termios_is_canonical_echo() is True


def test_f28_t1_tui_offers_a_newer_release_and_installs_it(runner, sandbox) -> None:
    """The TUI checks for a release in the background, shows a banner, and its dialog
    installs that exact tag and says a restart is needed."""
    payload = b"#!/bin/sh\necho mock-tdl-tui-v9.9.9\n"
    local_bin, local_runner = copy_tdl_to_sandbox(runner, "tui_update_bin")
    try:
        with (
            MultiDcMockCluster() as cluster,
            MockUpdateServer(tag_name="v9.9.9", payload_bytes=payload) as srv,
        ):
            bootstrap_authenticated_cluster(runner, cluster)
            env = notice_env(sandbox, None, srv.base_url, cluster.dc_map_env())
            with PtySession(
                [str(local_bin), "tui", "--no-animation"],
                env=env,
                cwd=sandbox.workdir,
                cols=100,
                rows=30,
            ) as pty_sess:
                pty_sess.read_until(
                    re.compile(
                        r"tdln 9\.9\.9 is available · you have \S+ +u update   U dismiss"
                    ),
                    timeout=15.0,
                    on_screen=True,
                )
                pty_sess.send_key("u")
                pty_sess.read_until(
                    re.compile(r"Enter update now   s skip 9\.9\.9   Esc later"),
                    timeout=5.0,
                    on_screen=True,
                )
                pty_sess.send_key("Enter")
                screen = pty_sess.read_until(
                    re.compile(r"Installed tdln 9\.9\.9"), timeout=20.0, on_screen=True
                )
                assert "Restart tdln to use it" in screen
                assert "tdln 9.9.9 installed · restart tdln to use it" in screen
                pty_sess.send_key("q")
                assert pty_sess.wait(timeout=5.0) == 0
            assert local_bin.read_bytes() == payload
            assert "/repos/beautifulrem/tdl-next/releases/tags/v9.9.9" in request_paths(
                srv
            )
    finally:
        local_runner.cleanup()
