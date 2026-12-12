from __future__ import annotations

import hashlib
import json
import secrets
import struct
import sys
from pathlib import Path

import pytest
import zstandard as zstd

from harness.fixtures import (
    TdataAccount,
    _tdesktop_create_local_key,
    _tdesktop_old_keys,
    aes_ige_decrypt,
    aes_ige_encrypt,
    create_symlink_escape_fixture,
    make_deterministic_bytes,
    tdesktop_file_key,
    write_backup_tdl,
    write_chat_export_json,
    write_media_file,
    write_tdata,
)
from harness.pty_driver import PtySession, VirtualScreen, str_display_width

pytestmark = pytest.mark.selftest


def test_pty_resize_cjk_screen_and_termios_check(sandbox) -> None:
    script = (
        "import os, signal, sys, termios, time, tty\n"
        "fd = sys.stdin.fileno()\n"
        "orig = termios.tcgetattr(fd)\n"
        "resized = []\n"
        "def on_winch(signum, frame):\n"
        "    sz = os.get_terminal_size(fd)\n"
        "    resized.append((sz.columns, sz.lines))\n"
        "signal.signal(signal.SIGWINCH, on_winch)\n"
        "tty.setraw(fd)\n"
        "sys.stdout.write('\\x1b[?1049h\\x1b[?25l\\x1b[2J\\x1b[1;1H\\x1b[32m测试中文进度條\\x1b[0m\\r\\nREADY\\r\\n')\n"
        "sys.stdout.flush()\n"
        "deadline = time.monotonic() + 5.0\n"
        "while not resized and time.monotonic() < deadline:\n"
        "    time.sleep(0.02)\n"
        "cols, rows = resized[-1] if resized else (0, 0)\n"
        "sys.stdout.write(f'SIZE={cols}x{rows}\\r\\n')\n"
        "sys.stdout.write('\\x1b[?25h\\x1b[?1049l')\n"
        "sys.stdout.flush()\n"
        "termios.tcsetattr(fd, termios.TCSADRAIN, orig)\n"
    )
    with PtySession(
        [sys.executable, "-c", script],
        env=sandbox.env(),
        cwd=sandbox.workdir,
        cols=80,
        rows=24,
    ) as pty_sess:
        pty_sess.read_until("READY", timeout=5.0)
        assert pty_sess.screen.alt_screen_active is True
        assert pty_sess.screen.cursor_visible is False
        assert pty_sess.screen.contains("测试中文进度條")
        assert str_display_width("测试中文进度條") == 14

        pty_sess.resize(36, 12)
        pty_sess.read_until(r"SIZE=36x12", timeout=5.0)
        rc = pty_sess.wait(timeout=5.0)
        assert rc == 0
        assert pty_sess.screen.exited_alt_screen_cleanly is True
        assert pty_sess.screen.showed_cursor_cleanly is True
        assert pty_sess.slave_termios_is_canonical_echo() is True

    # Negative check: child exits without restoring raw mode -> MUST detect False!
    leaked_script = (
        "import sys, tty\n"
        "tty.setraw(sys.stdin.fileno())\n"
        "sys.stdout.write('RAW_ONLY\\r\\n')\n"
        "sys.stdout.flush()\n"
        "sys.exit(1)\n"
    )
    with PtySession(
        [sys.executable, "-c", leaked_script], env=sandbox.env(), cwd=sandbox.workdir
    ) as pty_bad:
        pty_bad.read_until("RAW_ONLY", timeout=5.0)
        rc = pty_bad.wait(timeout=5.0)
        assert rc == 1
        assert pty_bad.slave_termios_is_canonical_echo() is False

    # split_stdout: only stderr is the terminal, and stdout larger than a pipe buffer
    # is collected whole instead of blocking the child.
    split_script = (
        "import os, sys\n"
        "sys.stderr.write(f'TTY={os.isatty(0)}:{os.isatty(1)}:{os.isatty(2)}\\r\\n')\n"
        "sys.stderr.flush()\n"
        "sys.stdout.write('x' * 200000 + '\\nEND\\n')\n"
    )
    with PtySession(
        [sys.executable, "-c", split_script],
        env=sandbox.env(),
        cwd=sandbox.workdir,
        split_stdout=True,
    ) as pty_split:
        assert pty_split.wait(timeout=10.0) == 0
    assert "TTY=False:False:True" in pty_split.raw_output.decode()
    assert b"END" not in pty_split.raw_output
    assert pty_split.stdout == "x" * 200000 + "\nEND\n"

    # VT100 charset designation sequences (\x1b(B, \x1b)0, \x1b*A, \x1b+2) must not leak designator bytes
    vs = VirtualScreen(cols=40, rows=5)
    vs.feed(b"\x1b(BHello\x1b)0 \x1b*AWorld\x1b+2!")
    assert vs.text() == "Hello World!"

    # Saved cursor is clamped on resize and reset on ESC c, and restoring clears _wrap_pending.
    vs2 = VirtualScreen(cols=40, rows=12)
    vs2.feed(b"\x1b[10;36H\x1b7")
    vs2.resize(10, 4)
    vs2.feed(b"\x1b8X\x1b[uY")
    assert vs2.lines()[3][9] == "Y"
    vs2.feed(b"\x1b[4;10HZ\x1b[s\x1bc\x1b8A")
    assert vs2.lines()[0].startswith("A")


def _decrypt_tdf_file(path: Path) -> bytes:
    raw = path.read_bytes()
    assert raw[:4] == b"TDF$"
    version = struct.unpack("<I", raw[4:8])[0]
    payload = raw[8:-16]
    checksum = raw[-16:]
    expected = hashlib.md5(
        payload + struct.pack("<II", len(payload), version) + b"TDF$"
    ).digest()
    assert checksum == expected
    return payload


def _read_qbytearray_be(buf: bytes, pos: int) -> tuple[bytes, int]:
    length = struct.unpack(">I", buf[pos : pos + 4])[0]
    pos += 4
    return buf[pos : pos + length], pos + length


def _decrypt_local(enc: bytes, key256: bytes) -> bytes:
    msg_key = enc[:16]
    aes_key, aes_iv = _tdesktop_old_keys(key256, msg_key)
    dec = aes_ige_decrypt(enc[16:], aes_key, aes_iv)
    assert hashlib.sha1(dec).digest()[:16] == msg_key
    return dec


def test_fixtures_media_json_kv_and_tdata_roundtrip(tmp_path: Path) -> None:
    # 1. Deterministic media + symlink escape + chat export JSON
    b1 = make_deterministic_bytes(4096, seed=7)
    b2 = make_deterministic_bytes(4096, seed=7)
    assert b1 == b2 and len(b1) == 4096

    media_path, sha = write_media_file(tmp_path / "sample.bin", 16384, seed=9)
    assert hashlib.sha256(media_path.read_bytes()).hexdigest() == sha

    secret_file, escape_link = create_symlink_escape_fixture(tmp_path / "downloads")
    assert escape_link.is_symlink()
    assert not (escape_link.resolve() / "secret.txt").is_relative_to(
        tmp_path / "downloads"
    )
    assert secret_file.exists()

    exp_path = write_chat_export_json(
        tmp_path / "export.json",
        chat_id=123456,
        messages=[{"id": 1, "type": "message", "file": "a.mp4"}],
    )
    assert json.loads(exp_path.read_text())["id"] == 123456

    # 2. AES-256-IGE roundtrip + .backup.tdln zstd roundtrip
    auth_key = make_deterministic_bytes(256, seed=99)
    ige_key = make_deterministic_bytes(32, seed=101)
    ige_iv = make_deterministic_bytes(32, seed=102)
    ige_pt = make_deterministic_bytes(64, seed=103)
    assert (
        aes_ige_decrypt(aes_ige_encrypt(ige_pt, ige_key, ige_iv), ige_key, ige_iv)
        == ige_pt
    )

    meta = {"default": {"app": b"tdl", "payload": b"native-backup-fixture"}}
    backup_tdl = write_backup_tdl(tmp_path / "test.backup.tdln", meta)
    decompressed = json.loads(
        zstd.ZstdDecompressor().decompress(backup_tdl.read_bytes())
    )
    assert "default" in decompressed and "payload" in decompressed["default"]

    # 3. tdata empty passcode & encrypted passcode roundtrip
    assert tdesktop_file_key("data") == "D877F783D5D3EF8C"
    for passcode in (b"", b"secret-passcode"):
        tdata_dir = tmp_path / ("tdata_empty" if not passcode else "tdata_pass")
        acc = TdataAccount(user_id=424242, main_dc=2, dc_keys={2: auth_key})
        write_tdata(tdata_dir, accounts=[acc], passcode=passcode, suffix="s")

        kd_payload = _decrypt_tdf_file(tdata_dir / "key_datas")
        pos = 0
        salt, pos = _read_qbytearray_be(kd_payload, pos)
        key_enc, pos = _read_qbytearray_be(kd_payload, pos)
        info_enc, pos = _read_qbytearray_be(kd_payload, pos)
        assert pos == len(kd_payload)

        passcode_key = _tdesktop_create_local_key(passcode, salt)
        key_inner = _decrypt_local(key_enc, passcode_key)
        klen = struct.unpack("<I", key_inner[:4])[0]
        local_key = key_inner[4 : 4 + klen]
        assert len(local_key) == 256

        info_dec = _decrypt_local(info_enc, local_key)
        acc_count = struct.unpack(">I", info_dec[4:8])[0]
        assert acc_count == 1

        mtp_payload = _decrypt_tdf_file(tdata_dir / f"{tdesktop_file_key('data')}s")
        mtp_enc, _ = _read_qbytearray_be(mtp_payload, 0)
        mtp_dec = _decrypt_local(mtp_enc, local_key)[4:]
        dbi_id, _main_len, wide_tag, uid, main_dc, kcount, dc_id = struct.unpack(
            ">IIQQIII", mtp_dec[:36]
        )
        assert dbi_id == 0x4B
        assert wide_tag == 0xFFFFFFFFFFFFFFFF
        assert uid == 424242
        assert main_dc == 2
        assert kcount == 1
        assert dc_id == 2
        assert mtp_dec[36 : 36 + 256] == auth_key


def test_python_generated_tdata_imports_via_pty(tdl_bin: Path, sandbox) -> None:
    tdata_root = sandbox.workdir / "tgdesktop"
    tdata_dir = tdata_root / "tdata"
    acc = TdataAccount(user_id=778899, main_dc=2, dc_keys={2: secrets.token_bytes(256)})
    write_tdata(tdata_dir, accounts=[acc], passcode=b"secret", suffix="s")

    argv = [
        str(tdl_bin),
        "login",
        "-T",
        "desktop",
        "-d",
        str(tdata_root),
        "-p",
        "secret",
    ]
    with PtySession(
        argv, env=sandbox.env(), cwd=sandbox.workdir, cols=100, rows=28
    ) as pty_sess:
        pty_sess.read_until("778899", timeout=10.0)
        pty_sess.drain(idle_ms=100.0, max_s=0.5)
        pty_sess.send_key("Enter")
        pty_sess.read_until(r"(?i)logout", timeout=10.0)
        pty_sess.drain(idle_ms=100.0, max_s=0.5)
        pty_sess.send("n\r")
        assert pty_sess.wait(timeout=10.0) == 0
