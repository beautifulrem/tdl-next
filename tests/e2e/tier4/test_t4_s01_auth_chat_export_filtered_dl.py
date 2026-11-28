"""Tier 4 Scenario 01: End-to-end phone/2FA login -> chat ls -> chat export -> filtered dl."""

from __future__ import annotations

from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from harness.mock_mtproto import MultiDcMockCluster
from helpers_m2 import (
    assert_mode_secure,
    assert_no_secrets_in_tree,
    find_sqlite_dbs,
    headless_env,
    inspect_sqlite_wal_and_integrity,
    login_via_code_pty,
)
from helpers_cluster import seed_file, sha256_file
from helpers_media import non_part_files, part_files

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier4

_PNG_MAGIC = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"


def test_t4_s01_phone_2fa_login_chat_ls_export_filtered_dl_and_checksum(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """E2E S01: 2FA PTY login -> chat ls -o json -> chat export -> filtered grouped dl -> SHA-256 & 0600."""
    secret_2fa = "t4-s01-2fa-pass"
    ns = "media"
    out_dir = sandbox.workdir / "s01_downloads"
    export_path = sandbox.workdir / "s01_export.json"

    with MultiDcMockCluster() as cluster:
        cluster.state.require_2fa = True

        seed_file(
            cluster,
            file_id=40101,
            dc_id=2,
            size=8192,
            seed=11,
            msg_id=11,
            file_name="small_skip.bin",
            text="skip this small file",
        )
        _, sha_12 = seed_file(
            cluster,
            file_id=40102,
            dc_id=2,
            size=65_536,
            seed=12,
            msg_id=12,
            file_name="album item:1?.bin",
            grouped_id=4010,
            magic_prefix=_PNG_MAGIC,
            text="album photo one",
        )
        _, sha_13 = seed_file(
            cluster,
            file_id=40103,
            dc_id=2,
            size=65_536,
            seed=13,
            msg_id=13,
            file_name="album item:2?.bin",
            grouped_id=4010,
            magic_prefix=_PNG_MAGIC,
            text="album photo two",
        )

        rc, login_out = login_via_code_pty(
            tdl_bin,
            sandbox,
            cluster,
            phone="+8613858528382",
            code="12345",
            password=secret_2fa,
            ns=ns,
            extra_env={"DBUS_SESSION_BUS_ADDRESS": ""},
        )
        assert rc == 0, f"Phone/2FA login failed ({rc}):\n{login_out}"
        assert secret_2fa not in login_out

        env = headless_env(sandbox, cluster.dc_map_env())

        ls_res = runner.run(["-n", ns, "chat", "ls", "-o", "json"], env=env, check=True)
        dialogs = ls_res.json()
        assert isinstance(dialogs, list)
        assert any(isinstance(d, dict) and d.get("id") == 2001 for d in dialogs)

        runner.run(
            [
                "-n",
                ns,
                "chat",
                "export",
                "-c",
                "testchannel",
                "-T",
                "id",
                "-i",
                "10,20",
                "--with-content",
                "-f",
                "Media.Size >= 32768",
                "-o",
                str(export_path),
            ],
            env=env,
            check=True,
        )
        export_text = export_path.read_text(encoding="utf-8")
        assert '"id": 12' in export_text or '"id":12' in export_text
        assert '"id": 13' in export_text or '"id":13' in export_text
        assert '"id": 11' not in export_text and '"id":11' not in export_text

        runner.run(
            [
                "-n",
                ns,
                "dl",
                "-f",
                str(export_path),
                "--group",
                "--template",
                "{{ .DialogID }}/{{ filenamify .FileName }}",
                "--rewrite-ext",
                "-d",
                str(out_dir),
            ],
            env=env,
            check=True,
        )

        assert not part_files(out_dir)
        downloaded = non_part_files(out_dir)
        assert len(downloaded) == 2
        for path in downloaded:
            assert path.parent.name in ("2001", "-1002001")
            assert path.suffix.lower() == ".png"
            for forbidden in (":", "?", "/"):
                assert forbidden not in path.name
        assert {sha256_file(p) for p in downloaded} == {sha_12, sha_13}

    dbs = find_sqlite_dbs(sandbox)
    assert dbs, "Expected SQLite DB under headless sandbox"
    for db in dbs:
        assert_mode_secure(db, expected_file_mode=0o600, expected_dir_mode=0o700)
        journal, integrity = inspect_sqlite_wal_and_integrity(db)
        assert journal == "wal"
        assert integrity == "ok"

    assert_no_secrets_in_tree(sandbox.root, [secret_2fa])
