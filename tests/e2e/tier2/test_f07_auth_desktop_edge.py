"""Feature F07 (Tier 2): Desktop `tdata` boundary, corruption, auto-detect, and symlink safety."""

from __future__ import annotations

import sys
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import TdataAccount, tdesktop_file_key, write_tdata
from harness.pty_driver import PtySession
from helpers_pty import finish_desktop_import
from helpers_state import write_corrupted_tdata

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def test_f07_t2_wrong_passcode_rejected_cleanly(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    tg_root = sandbox.workdir / "tg_p"
    write_tdata(
        tg_root / "tdata",
        accounts=[TdataAccount(user_id=123456, main_dc=2)],
        passcode=b"correct-pass",
        suffix="s",
    )
    res = runner.run(
        ["login", "-T", "desktop", "-d", str(tg_root), "-p", "wrong-pass"],
        input_text="",
    )
    res.assert_exit(2)
    combined = (res.stdout + res.stderr).lower()
    assert "panicked at" not in combined
    assert any(w in combined for w in ("pass", "decrypt", "key", "invalid", "error"))


def test_f07_t2_nonexistent_or_empty_dir_fails_explicitly(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    missing_dir = sandbox.workdir / "missing"
    empty_dir = sandbox.workdir / "empty"
    empty_dir.mkdir(parents=True, exist_ok=True)

    for target in (missing_dir, empty_dir):
        res = runner.run(["login", "-T", "desktop", "-d", str(target)], input_text="")
        res.assert_exit(6)
        combined = (res.stdout + res.stderr).lower()
        assert "panicked at" not in combined
        assert len(combined.strip()) > 0


@pytest.mark.parametrize(
    ("mode", "expected"),
    [("bad_magic", 2), ("bad_checksum", 2), ("missing_key_data", 5), ("truncated", 2)],
)
def test_f07_t2_corrupted_tdata_tdf_magic_checksum_and_truncated(
    runner: TdlRunner,
    sandbox: Sandbox,
    mode: str,
    expected: int,
) -> None:
    bad_root = sandbox.workdir / f"bad_{mode}"
    write_corrupted_tdata(bad_root / "tdata", mode)
    res = runner.run(["login", "-T", "desktop", "-d", str(bad_root)], input_text="")
    res.assert_exit(expected)
    combined = (res.stdout + res.stderr).lower()
    assert "panicked at" not in combined
    assert runner.run(["account", "ls", "--json"]).assert_ok().json() == []


def test_f07_t2_linux_snap_tilde_path_auto_detection(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    """Verify `$HOME`-relative Telegram Desktop auto-detection (including Linux snap `~` path)."""
    extra_env: dict[str, str] = {}
    if sys.platform.startswith("linux"):
        tdata_dir = (
            sandbox.home
            / "snap"
            / "telegram-desktop"
            / "6110"
            / ".local"
            / "share"
            / "TelegramDesktop"
            / "tdata"
        )
    elif sys.platform == "darwin":
        tdata_dir = (
            sandbox.home
            / "Library"
            / "Application Support"
            / "Telegram Desktop"
            / "tdata"
        )
    elif sys.platform.startswith("win"):
        tdata_dir = sandbox.xdg_config / "Telegram Desktop" / "tdata"
        extra_env["APPDATA"] = str(sandbox.xdg_config)
    else:
        tdata_dir = sandbox.home / ".local" / "share" / "Telegram Desktop" / "tdata"

    write_tdata(
        tdata_dir,
        accounts=[TdataAccount(user_id=556677, main_dc=2)],
        passcode=b"",
        suffix="s",
    )

    argv = [str(tdl_bin), "login", "-T", "desktop"]
    with PtySession(
        argv,
        env=sandbox.env(extra_env),
        cwd=sandbox.workdir,
        cols=100,
        rows=28,
    ) as pty_sess:
        pty_sess.read_until("556677", timeout=10.0)
        pty_sess.drain(idle_ms=80.0, max_s=0.4)
        output = finish_desktop_import(pty_sess)

    assert "556677" in output


@pytest.mark.parametrize(
    "filename",
    [f"{tdesktop_file_key('data')}s", "key_datas"],
    ids=["account", "key-data"],
)
def test_f07_t2_symlink_target_is_unchanged(
    runner: TdlRunner, sandbox: Sandbox, filename: str
) -> None:
    tg_root = sandbox.workdir / "tg_sym"
    tdata_dir = tg_root / "tdata"
    write_tdata(
        tdata_dir,
        accounts=[TdataAccount(user_id=887766, main_dc=2)],
        passcode=b"",
        suffix="s",
    )
    key = tdata_dir / filename
    sentinel = sandbox.workdir / "outside_sentinel"
    original = key.read_bytes()
    key.rename(sentinel)
    key.symlink_to(sentinel)
    res = runner.run(["-n", "sym_acc", "login", "-T", "desktop", "-d", str(tg_root)])
    res.assert_exit(5)
    assert "symlink" in res.stderr.lower()
    assert sentinel.read_bytes() == original
    assert runner.run(["account", "ls", "--json"]).assert_ok().json() == []
