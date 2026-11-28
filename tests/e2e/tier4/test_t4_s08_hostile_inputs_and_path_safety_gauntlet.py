"""Tier 4 Scenario 08: Hostile input, path traversal, symlink escape, corrupt DB/JSON, zstd bomb & bad TLS."""

from __future__ import annotations

from pathlib import Path

import pytest
from conftest import Sandbox
from harness.cli import TdlRunner
from harness.fixtures import (
    create_symlink_escape_fixture,
    write_corrupted_file,
    write_corrupted_sqlite,
)
from harness.mock_dc_client import MultiDcMockCluster
from harness.mock_net import MockHttpProxyServer
from helpers_cluster import sha256_file
from helpers_m2 import (
    assert_no_secrets_in_tree,
    find_sqlite_dbs,
    headless_env,
    seed_authenticated_env,
    seed_mock_media,
    write_zstd_bomb_backup_tdl,
)
from helpers_media import non_part_files

pytestmark = pytest.mark.tier4


def test_t4_s08_hostile_inputs_path_safety_corrupt_dbs_bomb_and_untrusted_tls_gauntlet(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """E2E S08: Template traversal, symlink escape, Windows reserved chars, corrupt JSON/SQLite, zstd bomb, untrusted HTTPS proxy."""
    outside_sentinel = sandbox.workdir / "outside_sentinel.txt"
    outside_sentinel.write_bytes(b"SENTINEL_UNTOUCHED")

    with (
        MultiDcMockCluster() as cluster,
        MockHttpProxyServer(auth_credentials=("pxu", "pxsecret99"), use_tls=True) as tls_proxy,
    ):
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        _, _, sha_con = seed_mock_media(
            cluster, file_id=40801, file_name="CON.txt", size=4096, seed=801, msg_id=11
        )
        _, _, sha_prn = seed_mock_media(
            cluster, file_id=40802, file_name="PRN", size=4096, seed=802, msg_id=12
        )
        _, _, sha_bad = seed_mock_media(
            cluster, file_id=40803, file_name='bad:file?.bin', size=4096, seed=803, msg_id=13
        )

        # 1. --template traversal & symlink escape contained safely.
        dl_sym_dir = sandbox.workdir / "s08_sym_dl"
        secret_file, escape_link = create_symlink_escape_fixture(dl_sym_dir)
        for bad_tmpl in ("../../etc/passwd", "../outside_sentinel.txt", f"{escape_link.name}/secret.txt"):
            res_trav = runner.run(
                [
                    "dl",
                    "-u",
                    "https://t.me/testchannel/13",
                    "-d",
                    str(dl_sym_dir),
                    "--template",
                    bad_tmpl,
                ],
                env=env,
            )
            assert res_trav.returncode != 0, f"Expected traversal rejection for {bad_tmpl!r}"
            assert "panicked at" not in res_trav.stderr.lower()
            assert outside_sentinel.read_bytes() == b"SENTINEL_UNTOUCHED"
            assert secret_file.read_bytes() == b"OUTSIDE_SECRET_DO_NOT_OVERWRITE"

        # 2. Windows reserved device names & illegal characters sanitized cleanly.
        for mid, expected_sha in ((11, sha_con), (12, sha_prn), (13, sha_bad)):
            win_dir = sandbox.workdir / f"s08_win_{mid}"
            win_dir.mkdir(parents=True, exist_ok=True)
            runner.run(
                [
                    "dl",
                    "-u",
                    f"https://t.me/testchannel/{mid}",
                    "-d",
                    str(win_dir),
                    "--template",
                    "{{ filenamify .FileName }}",
                ],
                env=env,
                check=True,
            )
            files = non_part_files(win_dir)
            assert len(files) == 1
            for ch in '<>:"/\\|?*':
                assert ch not in files[0].name
            assert files[0].stem.upper() not in {"CON", "PRN", "AUX", "NUL"}
            assert sha256_file(files[0]) == expected_sha

        # 3. Corrupted export JSON rejected without panic.
        bad_json = write_corrupted_file(sandbox.workdir / "corrupt_export.json")
        res_json = runner.run(
            ["dl", "-f", str(bad_json), "-d", str(sandbox.workdir / "s08_bad_json")],
            env=env,
        )
        assert res_json.returncode != 0
        assert "panicked at" not in (res_json.stdout + res_json.stderr).lower()

        # 4. Zstd decompression bomb rejected cleanly without OOM or corrupting state.
        bomb_tdl = write_zstd_bomb_backup_tdl(
            sandbox.workdir / "bomb.backup.tdl",
            uncompressed_bytes=128 * 1024 * 1024,
        )
        res_bomb = runner.run(["recover", "-f", str(bomb_tdl)], timeout=15.0)
        assert res_bomb.returncode != 0
        assert "panicked at" not in (res_bomb.stdout + res_bomb.stderr).lower()

        # 5. Untrusted self-signed HTTPS proxy cert rejected cleanly without leaking proxy credentials.
        tls_dir = sandbox.workdir / "s08_tls_dl"
        tls_dir.mkdir(parents=True, exist_ok=True)
        res_tls = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/13",
                "--proxy",
                tls_proxy.url,
                "--reconnect-timeout",
                "3s",
                "-d",
                str(tls_dir),
            ],
            env=env,
            timeout=15.0,
        )
        assert res_tls.returncode != 0
        assert len(tls_proxy.accepted_targets) == 0
        assert not non_part_files(tls_dir)
        assert "pxsecret99" not in res_tls.stdout
        assert "pxsecret99" not in res_tls.stderr
        assert "panicked at" not in res_tls.stderr.lower()

        # 6. Corrupted SQLite DB in isolated sub-sandbox detected cleanly without panic.
        corrupt_sb = Sandbox.create(sandbox.root / "corrupt_db_sb")
        corrupt_runner = TdlRunner(tdl_bin, corrupt_sb)
        try:
            corrupt_env = headless_env(corrupt_sb, cluster.dc_map_env())
            seed_authenticated_env(cluster, corrupt_sb, tdl_bin)
            dbs = find_sqlite_dbs(corrupt_sb)
            assert dbs, "Expected SQLite DB before corruption"
            for db in dbs:
                write_corrupted_sqlite(db)
            res_db = corrupt_runner.run(["account", "ls", "--json"], env=corrupt_env)
            assert res_db.returncode != 0
            assert "panicked at" not in (res_db.stdout + res_db.stderr).lower()
        finally:
            corrupt_runner.cleanup()

    assert_no_secrets_in_tree(sandbox.root, ["pxsecret99"])
