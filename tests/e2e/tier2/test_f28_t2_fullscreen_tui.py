from __future__ import annotations

import re
import signal
import sqlite3
import time
from collections.abc import Generator
from contextlib import closing, contextmanager
from pathlib import Path

import pytest

from harness.cli import TdlRunner
from harness.fixtures import TdataAccount, make_deterministic_bytes, write_tdata
from harness.mock_dc_client import MockMessage, MultiDcMockCluster
from harness.pty_driver import PtySession
from helpers_cluster import bootstrap_authenticated_cluster, free_tcp_port, sha256_file
from helpers_media import non_part_files
from helpers_pty import (
    assert_tui_clean_exit,
    assert_tui_frame,
    has_high_color_sgr,
    has_sgr_color,
    make_clean_pty_env,
    open_tui,
    seed_download_files,
    seed_m4_channels,
)
from helpers_state import tdln_db

pytestmark = pytest.mark.tier2


@contextmanager
def _open_media(
    runner: TdlRunner,
    cluster: MultiDcMockCluster,
    visible: str,
    output: Path | None = None,
    *,
    cols: int = 120,
    rows: int = 24,
) -> Generator[PtySession]:
    env = bootstrap_authenticated_cluster(runner, cluster)
    args = ["--view", "chats", "--no-animation"]
    if output is not None:
        args.extend(["-d", str(output)])
    with open_tui(
        runner.bin_path,
        runner.sandbox,
        make_clean_pty_env(runner.sandbox, env),
        *args,
        cols=cols,
        rows=rows,
        ready="Not loaded yet.",
    ) as tui:
        tui.send_key("Enter")
        tui.read_until(re.escape(visible), on_screen=True)
        yield tui
        assert_tui_clean_exit(tui)


def _download_selected(tui: PtySession, output: Path, timeout: float) -> None:
    tui.send_key("d")
    deadline = time.monotonic() + timeout
    while not non_part_files(output):
        assert time.monotonic() < deadline, tui.screen.text()
        tui.drain(idle_ms=50, max_s=0.2)


def test_media_scroll_crosses_text_only_pages_and_stops_at_history_end(runner) -> None:
    with MultiDcMockCluster() as cluster:
        seed_download_files(
            cluster, [(11, "older.bin", 1024, 11), (115, "recent.bin", 1024, 115)]
        )
        cluster.state.messages[2001].extend(MockMessage(id=i) for i in range(12, 115))
        with _open_media(runner, cluster, "recent.bin") as tui:
            assert "older.bin" not in tui.screen.text()
            cluster.faults.inject_stall(
                "messages.getHistory", stall_seconds=0.3, times=1
            )
            tui.send("lj")
            tui.read_until("Loading older", timeout=5, on_screen=True)
            assert "recent.bin" in tui.screen.text()
            tui.read_until("older.bin", timeout=10, on_screen=True)
            tui.read_until("End of history", timeout=10, on_screen=True)
            assert cluster.state.rpc_names.count("messages.getHistory") == 4
            tui.send("jjj")
            tui.drain(idle_ms=100, max_s=0.5)
        assert cluster.state.rpc_names.count("messages.getHistory") == 4


@pytest.mark.parametrize("query", ["needle", "#37"])
def test_media_search_finds_and_downloads_matches_beyond_the_first_page(
    runner, query: str
) -> None:
    output = runner.sandbox.workdir / "matched"
    with MultiDcMockCluster() as cluster:
        older, _ = seed_download_files(
            cluster,
            [(37, "old-NEEDLE.mp4", 4096, 37), (189, "new-needle.mp4", 4096, 189)],
        )
        cluster.state.messages[2001].extend(MockMessage(id=i) for i in range(38, 189))
        with _open_media(runner, cluster, "new-needle.mp4", output) as tui:
            tui.send("l/" + query)
            tui.read_until(query + "▏", timeout=5, on_screen=True)
            assert "old-NEEDLE.mp4" not in tui.screen.text()
            tui.send_key("Enter")
            tui.read_until("old-NEEDLE.mp4", timeout=5, on_screen=True)
            tui.read_until("End of history", timeout=5, on_screen=True)
            if query == "needle":
                assert "new-needle.mp4" in tui.screen.text()
                tui.send_key("PageDown")
                tui.send_key("PageUp")
                tui.send_key("Down")
            else:
                assert "new-needle.mp4" not in tui.screen.text()
            _download_selected(tui, output, timeout=8)
        (downloaded,) = non_part_files(output)
        assert sha256_file(downloaded) == older.sha256


def test_media_escape_stops_search_after_the_pending_page(runner) -> None:
    with MultiDcMockCluster() as cluster:
        seed_download_files(
            cluster, [(11, "old.bin", 1024, 11), (180, "recent.bin", 1024, 180)]
        )
        cluster.state.messages[2001].extend(MockMessage(id=i) for i in range(12, 180))
        with _open_media(runner, cluster, "recent.bin") as tui:
            cluster.faults.inject_stall(
                "messages.getHistory", stall_seconds=0.6, times=1
            )
            tui.send("l/missing")
            tui.send_key("Enter")
            tui.read_until("Searching history", timeout=5, on_screen=True)
            tui.send_key("Esc")
            tui.read_until("100 messages checked", timeout=5, on_screen=True)
            assert "recent.bin" in tui.screen.text()
            assert cluster.state.rpc_names.count("messages.getHistory") == 2
            tui.send_key("PageDown")
            tui.read_until("old.bin", timeout=10, on_screen=True)
            tui.read_until("End of history", timeout=5, on_screen=True)


def test_media_filter_downloads_only_the_matching_file(runner) -> None:
    output = runner.sandbox.workdir / "filtered"
    with MultiDcMockCluster() as cluster:
        wanted, _ = seed_download_files(
            cluster, [(11, "keep.MP4", 8192, 2801), (12, "other.pdf", 4096, 2802)]
        )
        with _open_media(
            runner, cluster, "other.pdf", output, cols=130, rows=30
        ) as tui:
            tui.send_key("l")
            tui.read_until(r"d\s+download", timeout=5, on_screen=True)
            tui.send("/mp4")
            tui.read_until("mp4▏", timeout=5, on_screen=True)
            tui.send_key("Enter")
            tui.read_until(r"d\s+download", timeout=5, on_screen=True)
            frame = tui.screen.text()
            assert "keep.MP4" in frame and "other.pdf" not in frame
            _download_selected(tui, output, timeout=10)
        (downloaded,) = non_part_files(output)
        assert sha256_file(downloaded) == wanted.sha256


@pytest.mark.parametrize("media", [False, True])
def test_chat_loading_can_retry_after_a_session_read_error(
    tdl_bin: Path, runner, sandbox, media: bool
) -> None:
    with MultiDcMockCluster() as cluster:
        seed_download_files(cluster, [(11, "retry.bin", 4096, 2822)])
        env = bootstrap_authenticated_cluster(runner, cluster)
        database = tdln_db(sandbox)
        with open_tui(
            tdl_bin,
            sandbox,
            make_clean_pty_env(sandbox, env),
            "--no-animation",
            cols=130,
            ready="Transfers",
        ) as tui:
            if media:
                tui.send_key("4")
                tui.read_until("Not loaded yet.", timeout=10, on_screen=True)

            # Make the revision lookup temporarily unavailable in the sandbox.
            with closing(sqlite3.connect(database, isolation_level=None)) as db:
                db.execute("ALTER TABLE app_metadata RENAME TO hidden_metadata")
                try:
                    tui.send_key("Enter" if media else "4")
                    tui.read_until(
                        re.compile(
                            r"Could not verify|Couldn't load this chat|Can't reach Telegram"
                        ),
                        timeout=5,
                        on_screen=True,
                    )
                finally:
                    db.execute("ALTER TABLE hidden_metadata RENAME TO app_metadata")

            if not media:
                tui.send_key("1")
                tui.read_until("Transfers", timeout=5, on_screen=True)
                tui.send_key("4")
                tui.read_until("Not loaded yet.", timeout=5, on_screen=True)
            tui.send_key("Enter")
            tui.read_until("retry.bin", timeout=5, on_screen=True)
            assert_tui_clean_exit(tui)


def test_f28_t2_desktop_import_reopens_the_session_in_place(
    tdl_bin: Path, sandbox
) -> None:
    with MultiDcMockCluster() as cluster:
        seed_m4_channels(cluster)
        key = make_deterministic_bytes(256, seed=2802)
        cluster.seed_auth_key(key)
        write_tdata(
            sandbox.workdir / "desktop" / "tdata",
            accounts=[TdataAccount(user_id=2802, main_dc=1, dc_keys={1: key})],
        )
        with open_tui(
            tdl_bin, sandbox, make_clean_pty_env(sandbox, cluster.dc_map_env())
        ) as tui:
            tui.send_key("i")
            tui.read_until("Import Telegram Desktop", timeout=5, on_screen=True)
            tui.send("desktop")
            tui.send(b"\x1bOQ")  # F2, inspect
            tui.read_until("user 2802", timeout=5, on_screen=True)
            tui.send_key("Enter")
            signed_in = re.compile(r"signed in\s+2802")
            tui.read_until(signed_in, timeout=10, on_screen=True)
            tui.send_key("4")
            tui.read_until("Forum Topic", timeout=10, on_screen=True)
            tui.send_key("6")
            tui.read_until(signed_in, timeout=5, on_screen=True)
            assert b"Session changed" not in tui.raw_output
            assert_tui_clean_exit(tui)


def test_f28_t2_cjk_and_unicode_wide_char_layout_bounds(
    runner, tdl_bin: Path, sandbox
) -> None:
    out_dir = sandbox.workdir / "cjk_tui_dl"
    out_dir.mkdir(parents=True, exist_ok=True)
    with MultiDcMockCluster() as cluster:
        seed_m4_channels(cluster)
        seeded = seed_download_files(
            cluster,
            [(11, "中文文件_テスト.mp4", 64 * 1024, 121)],
        )[0]
        bootstrap_authenticated_cluster(runner, cluster)
        runner.run(
            ["dl", "-u", seeded.url, "-d", str(out_dir)],
            env=cluster.dc_map_env(),
        ).assert_ok()

        env = make_clean_pty_env(sandbox, cluster.dc_map_env())
        for cols, rows in ((80, 24), (48, 20)):
            with open_tui(tdl_bin, sandbox, env, cols=cols, rows=rows) as pty_sess:
                pty_sess.drain(idle_ms=150.0, max_s=1.0)
                frame_lines = assert_tui_frame(pty_sess)
                all_lines: list[str] = list(frame_lines)

                for _ in range(5):
                    pty_sess.send_key("Tab")
                    pty_sess.drain(idle_ms=180.0, max_s=1.0)
                    frame_lines = assert_tui_frame(pty_sess)
                    all_lines.extend(frame_lines)

                assert any(
                    tok in ln
                    for ln in all_lines
                    for tok in ("测试频道", "日本語テスト", "中文文件")
                ), "Expected intact single-row CJK channel or filename in TUI frames"

                assert_tui_clean_exit(pty_sess)
                raw_text = pty_sess.raw_output.decode("utf-8", errors="replace")
                assert "underflow" not in raw_text.lower()
                assert "overflow" not in raw_text.lower()


def test_f28_t2_live_resize_narrow_wide_narrow(runner, tdl_bin: Path, sandbox) -> None:
    with MultiDcMockCluster() as cluster:
        seed_m4_channels(cluster)
        bootstrap_authenticated_cluster(runner, cluster)
        env = make_clean_pty_env(sandbox, cluster.dc_map_env())
        with open_tui(tdl_bin, sandbox, env, cols=80, rows=24) as pty_sess:
            assert_tui_frame(pty_sess)

            steps = (
                (30, 12, "j"),
                (140, 40, "Tab"),
                (24, 10, "k"),
            )
            for _cols, rows, key in steps:
                pty_sess.resize(_cols, rows)
                pty_sess.drain(idle_ms=150.0, max_s=1.0)
                pty_sess.send_key(key)
                pty_sess.drain(idle_ms=150.0, max_s=1.0)
                assert_tui_frame(
                    pty_sess,
                    require_view_header=(_cols >= 30),
                )

            assert_tui_clean_exit(pty_sess)
            raw_text = pty_sess.raw_output.decode("utf-8", errors="replace")
            assert "underflow" not in raw_text.lower()
            assert "overflow" not in raw_text.lower()


def test_f28_t2_no_color_and_low_color_term_compat(
    runner, tdl_bin: Path, sandbox
) -> None:
    with MultiDcMockCluster() as cluster:
        bootstrap_authenticated_cluster(runner, cluster)
        env = sandbox.env(
            {
                **cluster.dc_map_env(),
                "NO_COLOR": "1",
                "TERM": "vt100",
                "COLORTERM": "",
            }
        )
        with open_tui(tdl_bin, sandbox, env, cols=80, rows=24) as pty_sess:
            assert pty_sess.screen.alt_screen_active is True
            pty_sess.send_key("Tab")
            pty_sess.drain(idle_ms=150.0, max_s=1.0)
            assert_tui_clean_exit(pty_sess)
            assert not has_high_color_sgr(pty_sess.raw_output)
            assert not has_sgr_color(pty_sess.raw_output)


@pytest.mark.parametrize("sig", [signal.SIGINT, signal.SIGTERM])
def test_f28_t2_sigint_and_sigterm_restore_raw_mode_and_alt_screen(
    runner, tdl_bin: Path, sandbox, sig: signal.Signals
) -> None:
    with MultiDcMockCluster() as cluster:
        bootstrap_authenticated_cluster(runner, cluster)
        env = make_clean_pty_env(sandbox, cluster.dc_map_env())
        with open_tui(tdl_bin, sandbox, env, cols=80, rows=24) as pty_sess:
            assert pty_sess.screen.alt_screen_active is True

            pty_sess.signal(sig)
            rc = pty_sess.wait(timeout=5.0)
            assert rc == 128 + sig.value
            assert pty_sess.screen.exited_alt_screen_cleanly is True
            assert pty_sess.screen.showed_cursor_cleanly is True
            assert pty_sess.slave_termios_is_canonical_echo() is True


def test_f28_t2_offline_or_unauthenticated_tui_graceful_degradation(
    tdl_bin: Path, sandbox
) -> None:
    closed_port = free_tcp_port()
    env = make_clean_pty_env(
        sandbox,
        {"TDLN_MTPROTO_ENDPOINT": f"127.0.0.1:{closed_port}"},
    )
    with open_tui(tdl_bin, sandbox, env, cols=80, rows=24) as pty_sess:
        assert pty_sess.screen.alt_screen_active is True
        for _ in range(5):
            pty_sess.send_key("Tab")
            pty_sess.drain(idle_ms=120.0, max_s=0.8)
        assert pty_sess.screen.alt_screen_active is True
        assert_tui_clean_exit(pty_sess)


def test_f28_t2_rapid_key_burst_across_views(runner, tdl_bin: Path, sandbox) -> None:
    with MultiDcMockCluster() as cluster:
        seed_m4_channels(cluster)
        bootstrap_authenticated_cluster(runner, cluster)
        env = make_clean_pty_env(sandbox, cluster.dc_map_env())
        with open_tui(tdl_bin, sandbox, env, cols=90, rows=26) as pty_sess:
            assert pty_sess.screen.alt_screen_active is True
            for key in (
                "Tab",
                "j",
                "k",
                "?",
                "Esc",
                "Tab",
                "j",
                "BackTab",
                "Tab",
                "Tab",
                "Tab",
                "q",
            ):
                pty_sess.send_key(key)

            rc = pty_sess.wait(timeout=10.0)
            raw_text = pty_sess.raw_output.decode("utf-8", errors="replace")
            assert rc == 0
            assert "panicked at" not in raw_text
            assert pty_sess.screen.exited_alt_screen_cleanly is True
            assert pty_sess.screen.showed_cursor_cleanly is True
            assert pty_sess.slave_termios_is_canonical_echo() is True


def test_f28_t2_namespace_switch_keeps_tui_alive(
    runner, tdl_bin: Path, sandbox
) -> None:
    with MultiDcMockCluster() as cluster:
        seed_m4_channels(cluster)
        for ns in ("default", "zzzz"):
            bootstrap_authenticated_cluster(runner, cluster, ns=ns)
        env = make_clean_pty_env(sandbox, cluster.dc_map_env())
        with open_tui(
            tdl_bin, sandbox, env, "--view", "accounts", ready=re.compile(r"zzzz")
        ) as pty_sess:
            pty_sess.drain(idle_ms=150.0, max_s=1.0)
            assert "default" in pty_sess.screen.text(), (
                "Accounts view must list every namespace"
            )
            pty_sess.send_key("j")
            pty_sess.drain(idle_ms=100.0, max_s=0.5)
            pty_sess.send_key("Enter")
            # Namespace rows are sorted; active is `default`, so j+Enter selects `zzzz`.
            # The TUI must stay alive through the engine rebind and show the new namespace.
            pty_sess.read_until(re.compile(r"ns:zzzz"), timeout=15.0, on_screen=True)
            # The switched frame can render moments before an erroneous shutdown,
            # so let the worker settle before asserting the process is still alive.
            time.sleep(2.0)
            pty_sess.drain(idle_ms=150.0, max_s=1.0)
            assert pty_sess._proc is not None and pty_sess._proc.poll() is None, (
                "TUI process exited during namespace switch"
            )
            assert "ns:zzzz" in pty_sess.screen.text()
            assert_tui_frame(pty_sess)
            assert_tui_clean_exit(pty_sess)
