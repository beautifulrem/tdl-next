"""Feature F07 (Tier 2): Desktop `tdata` boundary, corruption, auto-detect, and symlink safety."""

from __future__ import annotations

import os
import re
import sys
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import TdataAccount, tdesktop_file_key, write_tdata
from harness.pty_driver import PtySession
from helpers_state import find_sqlite_dbs, write_corrupted_tdata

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
    assert res.returncode != 0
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
        assert res.returncode != 0
        combined = (res.stdout + res.stderr).lower()
        assert "panicked at" not in combined
        assert len(combined.strip()) > 0


@pytest.mark.parametrize(
    "mode",
    ["bad_magic", "bad_checksum", "missing_key_data", "truncated"],
)
def test_f07_t2_corrupted_tdata_tdf_magic_checksum_and_truncated(
    runner: TdlRunner,
    sandbox: Sandbox,
    mode: str,
) -> None:
    bad_root = sandbox.workdir / f"bad_{mode}"
    write_corrupted_tdata(bad_root / "tdata", mode)
    res = runner.run(["login", "-T", "desktop", "-d", str(bad_root)], input_text="")
    assert res.returncode != 0
    combined = (res.stdout + res.stderr).lower()
    assert "panicked at" not in combined
    assert not find_sqlite_dbs(sandbox) or (
        runner.run(["account", "ls", "--json"]).json() in ([], {"accounts": []})
    )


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
        tdata_dir = (
            sandbox.home / ".local" / "share" / "Telegram Desktop" / "tdata"
        )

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
        pty_sess.send_key("Enter")
        pty_sess.read_until(re.compile(r"logout", re.IGNORECASE), timeout=10.0)
        pty_sess.drain(idle_ms=80.0, max_s=0.4)
        pty_sess.send("n\r")
        rc = pty_sess.wait(timeout=10.0)
        output = pty_sess.raw_output.decode("utf-8", errors="replace")
        assert rc == 0, f"Auto-detect desktop login failed ({rc}):\n{output}"

    assert "556677" in output


def test_f07_t2_symlink_tdata_directory_traversal_or_escape_safety(
    tdl_bin: Path,
    sandbox: Sandbox,
) -> None:
    outside_sentinel = sandbox.workdir / "outside_sentinel_tdata"
    tg_root = sandbox.workdir / "tg_sym"
    tdata_dir = tg_root / "tdata"
    write_tdata(
        tdata_dir,
        accounts=[TdataAccount(user_id=887766, main_dc=2)],
        passcode=b"",
        suffix="s",
    )

    # Replace the actual suffixed account key file (D877F783D5D3EF8Cs) with a symlink
    # to `outside_sentinel` containing the real TDF payload so a vulnerable implementation
    # that reads through symlinks and unlinks `realpath(p)` on logout deletes `outside_sentinel`.
    key_name = tdesktop_file_key("data")
    real_key_file = tdata_dir / f"{key_name}s"
    orig_key_bytes = real_key_file.read_bytes()
    outside_sentinel.write_bytes(orig_key_bytes)
    real_key_file.unlink()
    os.symlink(outside_sentinel, real_key_file)

    argv = [str(tdl_bin), "-n", "sym_acc", "login", "-T", "desktop", "-d", str(tg_root)]
    exited_early = False
    with PtySession(argv, env=sandbox.env(), cwd=sandbox.workdir, cols=100, rows=28) as pty_sess:
        try:
            pty_sess.read_until("887766", timeout=10.0)
            pty_sess.drain(idle_ms=80.0, max_s=0.4)
            pty_sess.send_key("Enter")
            pty_sess.read_until(re.compile(r"logout", re.IGNORECASE), timeout=10.0)
            pty_sess.drain(idle_ms=80.0, max_s=0.4)
            pty_sess.send("y\r")
        except EOFError:
            exited_early = True
        rc = pty_sess.wait(timeout=10.0)
        output = pty_sess.raw_output.decode("utf-8", errors="replace")

    assert "panicked at" not in output.lower()
    assert rc >= 0
    if exited_early:
        assert rc != 0 and output.strip(), (
            f"Expected non-zero error when rejecting symlinked tdata early, got rc={rc}, output={output!r}"
        )
    assert outside_sentinel.exists()
    assert outside_sentinel.read_bytes() == orig_key_bytes

    # Also verify symlinked `key_datas` pointing outside tdata cannot corrupt or delete target.
    outside_key_sentinel = sandbox.workdir / "outside_key_sentinel"
    tg_root_kd = sandbox.workdir / "tg_sym_kd"
    tdata_kd = tg_root_kd / "tdata"
    write_tdata(
        tdata_kd,
        accounts=[TdataAccount(user_id=887767, main_dc=2)],
        passcode=b"",
        suffix="s",
    )
    key_datas_file = tdata_kd / "key_datas"
    orig_key_datas_bytes = key_datas_file.read_bytes()
    outside_key_sentinel.write_bytes(orig_key_datas_bytes)
    key_datas_file.unlink()
    os.symlink(outside_key_sentinel, key_datas_file)

    argv_kd = [str(tdl_bin), "-n", "sym_kd", "login", "-T", "desktop", "-d", str(tg_root_kd)]
    exited_early_kd = False
    with PtySession(
        argv_kd, env=sandbox.env(), cwd=sandbox.workdir, cols=100, rows=28
    ) as pty_sess:
        try:
            pty_sess.read_until("887767", timeout=10.0)
            pty_sess.drain(idle_ms=80.0, max_s=0.4)
            pty_sess.send_key("Enter")
            pty_sess.read_until(re.compile(r"logout", re.IGNORECASE), timeout=10.0)
            pty_sess.drain(idle_ms=80.0, max_s=0.4)
            pty_sess.send("y\r")
        except EOFError:
            exited_early_kd = True
        rc_kd = pty_sess.wait(timeout=10.0)
        output_kd = pty_sess.raw_output.decode("utf-8", errors="replace")

    assert "panicked at" not in output_kd.lower()
    assert rc_kd >= 0
    if exited_early_kd:
        assert rc_kd != 0 and output_kd.strip()
    assert outside_key_sentinel.exists()
    assert outside_key_sentinel.read_bytes() == orig_key_datas_bytes
