"""Feature F13 (Tier 1): Path, symlink, TOCTOU & filename safety (benign paths)."""

from __future__ import annotations

import hashlib
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import make_deterministic_bytes
from harness.mock_dc_client import MockFile, MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster
from helpers_state import seed_mock_media

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1


def test_f13_t1_allows_normal_file_within_dir(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        _msg, _data, sha_expected = seed_mock_media(
            cluster,
            file_id=13101,
            file_name="normal_doc.bin",
            size=4096,
            seed=31,
            msg_id=11,
        )
        dl_dir = sandbox.workdir / "safe_dl"
        dl_dir.mkdir(parents=True, exist_ok=True)
        runner.run(
            ["dl", "-u", "https://t.me/testchannel/11", "-d", str(dl_dir)],
            env=env,
        ).assert_ok()

        files = [p for p in dl_dir.rglob("*") if p.is_file()]
        assert len(files) == 1
        assert files[0].resolve().is_relative_to(dl_dir.resolve())
        assert hashlib.sha256(files[0].read_bytes()).hexdigest() == sha_expected


def test_f13_t1_allows_nested_subdir_template_within_dir(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        _msg, _data, sha_expected = seed_mock_media(
            cluster,
            file_id=13102,
            file_name="nested.bin",
            size=4096,
            seed=32,
            msg_id=11,
        )
        dl_dir = sandbox.workdir / "nested_dl"
        dl_dir.mkdir(parents=True, exist_ok=True)
        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "-d",
                str(dl_dir),
                "--template",
                "{{ .DialogID }}/{{ .MessageID }}_{{ filenamify .FileName }}",
            ],
            env=env,
        ).assert_ok()

        target = dl_dir / "2001" / "11_nested.bin"
        assert target.is_file()
        assert target.resolve().is_relative_to(dl_dir.resolve())
        assert hashlib.sha256(target.read_bytes()).hexdigest() == sha_expected


def test_f13_t1_creates_missing_output_dir_automatically(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        _msg, _data, sha_expected = seed_mock_media(
            cluster,
            file_id=13103,
            file_name="auto_dir.bin",
            size=4096,
            seed=33,
            msg_id=11,
        )
        dl_dir = sandbox.workdir / "a" / "b" / "downloads"
        assert not dl_dir.exists()

        runner.run(
            ["dl", "-u", "https://t.me/testchannel/11", "-d", str(dl_dir)],
            env=env,
        ).assert_ok()

        files = [p for p in dl_dir.rglob("*") if p.is_file()]
        assert len(files) == 1
        assert hashlib.sha256(files[0].read_bytes()).hexdigest() == sha_expected


def test_f13_t1_sanitizes_unicode_and_spaces_in_filename(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        _msg, _data, sha_expected = seed_mock_media(
            cluster,
            file_id=13104,
            file_name="测试 文件名 (v1).txt",
            size=4096,
            seed=34,
            msg_id=11,
            mime_type="text/plain",
        )
        dl_dir = sandbox.workdir / "unicode_dl"
        dl_dir.mkdir(parents=True, exist_ok=True)
        runner.run(
            ["dl", "-u", "https://t.me/testchannel/11", "-d", str(dl_dir)],
            env=env,
        ).assert_ok()

        files = [p for p in dl_dir.iterdir() if p.is_file()]
        assert len(files) == 1
        assert "测试" in files[0].name
        assert files[0].resolve().is_relative_to(dl_dir.resolve())
        assert hashlib.sha256(files[0].read_bytes()).hexdigest() == sha_expected


def test_f13_t1_skip_same_respects_rewrite_ext_and_containment(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    # Real PNG magic header followed by deterministic payload so --rewrite-ext rewrites .bin -> .png
    png_payload = b"\x89PNG\r\n\x1a\n" + make_deterministic_bytes(4088, seed=35)
    sha_expected = hashlib.sha256(png_payload).hexdigest()

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        mock_file = MockFile(
            file_id=13105,
            dc_id=1,
            data=png_payload,
            file_name="image.bin",
            mime_type="image/png",
        )
        cluster.state.register_file(mock_file, chat_id=2001, msg_id=11)

        dl_dir = sandbox.workdir / "rewrite_dl"
        dl_dir.mkdir(parents=True, exist_ok=True)
        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "-d",
                str(dl_dir),
                "--rewrite-ext",
            ],
            env=env,
        ).assert_ok()

        expected_png = dl_dir / "2001_11_image.png"
        assert expected_png.is_file()
        assert expected_png.resolve().is_relative_to(dl_dir.resolve())
        assert hashlib.sha256(expected_png.read_bytes()).hexdigest() == sha_expected

        before_get_file = sum(
            1 for e in cluster.state.audit_log if e.rpc_name == "upload.getFile"
        )
        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "-d",
                str(dl_dir),
                "--rewrite-ext",
                "--skip-same",
            ],
            env=env,
        ).assert_ok()
        after_get_file = sum(
            1 for e in cluster.state.audit_log if e.rpc_name == "upload.getFile"
        )
        assert after_get_file == before_get_file
        assert not list(dl_dir.rglob("*.part"))
        assert not list(dl_dir.rglob("*.tmp"))
