"""Tier 5: Reject port/userinfo in Telegram HTTP message and peer URLs."""

from __future__ import annotations

from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from harness.mock_mtproto import MultiDcMockCluster
from helpers_m2 import seed_authenticated_env, seed_mock_media
from helpers_cluster import sha256_file
from helpers_media import non_part_files

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier5


@pytest.mark.parametrize(
    "malformed_url",
    [
        "https://user:pass@t.me:8443/testchannel/11",
        "https://user@t.me/testchannel/11",
        "https://t.me:8443/c/2001/11",
        "https://t.me:443/c/2001/11",
        "http://user:pass@telegram.me/s/testchannel/11",
        "https://telegram.dog:8080/testchannel/10/11",
    ],
)
def test_t5_dl_rejects_userinfo_and_port_in_tme_urls(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
    malformed_url: str,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        seed_mock_media(
            cluster,
            file_id=50101,
            file_name="g01.bin",
            size=4096,
            msg_id=11,
        )
        dl_dir = sandbox.workdir / "dl_g01"
        dl_dir.mkdir(parents=True, exist_ok=True)
        res = runner.run(
            ["dl", "-u", malformed_url, "-d", str(dl_dir)],
            env=env,
            timeout=15.0,
        )
        res.assert_exit(2)
        assert list(dl_dir.iterdir()) == []
        combined = (res.stdout + res.stderr).lower()
        assert "unexpected port or userinfo" in combined or "invalid" in combined


@pytest.mark.parametrize(
    "malformed_tg_uri",
    [
        "tg://user:pass@resolve:8443?domain=testchannel&post=11",
        "tg://user@resolve?domain=testchannel&post=11",
        "tg://resolve:8443?domain=testchannel&post=11",
        "tg://privatepost:443?channel=2001&post=11",
        "TG://USER@RESOLVE:8443?domain=testchannel&post=11",
    ],
)
def test_t5_dl_rejects_userinfo_and_port_in_tg_uris(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
    malformed_tg_uri: str,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        seed_mock_media(
            cluster,
            file_id=50102,
            file_name="g09_bad.bin",
            size=4096,
            msg_id=11,
        )
        dl_dir = sandbox.workdir / "dl_g09_bad"
        dl_dir.mkdir(parents=True, exist_ok=True)
        res = runner.run(
            ["dl", "-u", malformed_tg_uri, "-d", str(dl_dir)],
            env=env,
            timeout=15.0,
        )
        res.assert_exit(2)
        assert list(dl_dir.iterdir()) == []
        combined = (res.stdout + res.stderr).lower()
        assert "unexpected port or userinfo" in combined or "invalid" in combined


@pytest.mark.parametrize(
    "uppercase_tg_uri",
    [
        "TG://RESOLVE?domain=testchannel&post=11",
        "TG://PRIVATEPOST?channel=2001&post=11",
    ],
)
def test_t5_dl_accepts_uppercase_tg_hosts(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
    uppercase_tg_uri: str,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        _, _, expected_sha = seed_mock_media(
            cluster,
            file_id=50103,
            file_name="g09_upper.bin",
            size=4096,
            msg_id=11,
        )
        dl_dir = sandbox.workdir / "dl_g09_upper"
        dl_dir.mkdir(parents=True, exist_ok=True)
        runner.run(
            ["dl", "-u", uppercase_tg_uri, "-d", str(dl_dir)],
            env=env,
            timeout=15.0,
            check=True,
        )
        files = non_part_files(dl_dir)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha
