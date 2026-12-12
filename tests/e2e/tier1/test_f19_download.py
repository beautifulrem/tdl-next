from __future__ import annotations

import re
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import write_chat_export_json
from harness.mock_dc_client import MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster, seed_file, sha256_file
from helpers_media import non_part_files

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1


def test_f19_t1_dl_and_download_alias_from_url_and_template(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Both `dl` and `download` aliases render --template filenames and verify SHA-256."""
    out1 = sandbox.workdir / "out1"
    out2 = sandbox.workdir / "out2"
    out1.mkdir(parents=True, exist_ok=True)
    out2.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=19001,
            dc_id=2,
            size=128 * 1024,
            seed=60,
            file_name="sample.bin",
        )

        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "-d",
                str(out1),
                "--template",
                "{{ .DialogID }}_{{ .MessageID }}_{{ .FileName }}",
            ],
            env=env,
            check=True,
        )
        files1 = non_part_files(out1, recursive=False)
        assert len(files1) == 1
        assert re.fullmatch(r"(?:-100)?2001_11_sample\.bin", files1[0].name)
        assert sha256_file(files1[0]) == expected_sha

        runner.run(
            ["download", "-u", "https://t.me/testchannel/11", "-d", str(out2)],
            env=env,
            check=True,
        )
        files2 = non_part_files(out2, recursive=False)
        assert len(files2) == 1
        assert sha256_file(files2[0]) == expected_sha


def test_f19_t1_download_from_exported_json_file(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`tdl dl -f export.json` downloads all media entries listed in the JSON export."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, sha1 = seed_file(
            cluster,
            file_id=19002,
            dc_id=2,
            size=65_536,
            seed=61,
            msg_id=11,
            file_name="a.bin",
        )
        _, sha2 = seed_file(
            cluster,
            file_id=19003,
            dc_id=2,
            size=98_304,
            seed=62,
            msg_id=12,
            file_name="b.bin",
        )

        export_path = write_chat_export_json(
            sandbox.workdir / "export.json",
            chat_id=2001,
            messages=[
                {"id": 11, "type": "message", "file": "a.bin"},
                {"id": 12, "type": "message", "file": "b.bin"},
            ],
        )

        runner.run(
            ["dl", "-f", str(export_path), "-d", str(out_dir)],
            env=env,
            check=True,
        )

        assert {sha256_file(p) for p in non_part_files(out_dir, recursive=False)} == {
            sha1,
            sha2,
        }


def test_f19_t1_include_and_exclude_ext_filters(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """-i/--include and -e/--exclude filter media downloads by file extension."""
    out_inc = sandbox.workdir / "out_inc"
    out_exc = sandbox.workdir / "out_exc"
    out_inc.mkdir(parents=True, exist_ok=True)
    out_exc.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, sha_mp4 = seed_file(
            cluster,
            file_id=19004,
            dc_id=2,
            size=65_536,
            seed=63,
            msg_id=11,
            file_name="video.mp4",
            mime_type="video/mp4",
        )
        _, sha_txt = seed_file(
            cluster,
            file_id=19005,
            dc_id=2,
            size=32_768,
            seed=64,
            msg_id=12,
            file_name="notes.txt",
            mime_type="text/plain",
        )

        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "-u",
                "https://t.me/c/2001/12",
                "-i",
                "mp4",
                "-d",
                str(out_inc),
            ],
            env=env,
            check=True,
        )
        inc_files = non_part_files(out_inc, recursive=False)
        assert len(inc_files) == 1
        assert inc_files[0].suffix == ".mp4"
        assert sha256_file(inc_files[0]) == sha_mp4

        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "-u",
                "https://t.me/c/2001/12",
                "-e",
                "mp4",
                "-d",
                str(out_exc),
            ],
            env=env,
            check=True,
        )
        exc_files = non_part_files(out_exc, recursive=False)
        assert len(exc_files) == 1
        assert exc_files[0].suffix == ".txt"
        assert sha256_file(exc_files[0]) == sha_txt


def test_f19_t1_group_album_auto_detects_all_items(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`dl --group` given one URL in an album downloads every item sharing grouped_id."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        expected_shas: set[str] = set()
        for idx in range(3):
            _, sha = seed_file(
                cluster,
                file_id=19010 + idx,
                dc_id=2,
                size=65_536,
                seed=70 + idx,
                msg_id=11 + idx,
                file_name=f"album_{idx}.jpg",
                mime_type="image/jpeg",
                grouped_id=9001,
            )
            expected_shas.add(sha)

        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "--group", "-d", str(out_dir)],
            env=env,
            check=True,
        )

        assert {
            sha256_file(p) for p in non_part_files(out_dir, recursive=False)
        } == expected_shas


def test_f19_t1_rewrite_ext_and_desc_order(runner: TdlRunner, sandbox: Sandbox) -> None:
    """--rewrite-ext corrects mismatched extensions alongside multi-message --desc download."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)
    png_magic = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, sha11 = seed_file(
            cluster,
            file_id=19020,
            dc_id=2,
            size=65_536,
            seed=80,
            msg_id=11,
            file_name="pic11.bin",
            magic_prefix=png_magic,
        )
        _, sha12 = seed_file(
            cluster,
            file_id=19021,
            dc_id=2,
            size=65_536,
            seed=81,
            msg_id=12,
            file_name="pic12.bin",
            magic_prefix=png_magic,
        )

        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "-u",
                "https://t.me/c/2001/12",
                "--rewrite-ext",
                "--desc",
                "-d",
                str(out_dir),
            ],
            env=env,
            check=True,
        )

        files = non_part_files(out_dir, recursive=False)
        assert len(files) == 2
        assert all(f.suffix.lower() == ".png" for f in files)
        assert {sha256_file(f) for f in files} == {sha11, sha12}


def test_f19_t1_template_lower_and_upper_transforms(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`dl --template` supports `lower` and `upper` safe filename transforms."""
    out_lower = sandbox.workdir / "out_lower"
    out_upper = sandbox.workdir / "out_upper"
    out_lower.mkdir(parents=True, exist_ok=True)
    out_upper.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, sha_low = seed_file(
            cluster,
            file_id=19030,
            dc_id=2,
            size=4096,
            seed=82,
            msg_id=11,
            file_name="My Sample Video.MP4",
        )
        _, sha_up = seed_file(
            cluster,
            file_id=19031,
            dc_id=2,
            size=4096,
            seed=83,
            msg_id=12,
            file_name="upper_case.bin",
        )

        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "-d",
                str(out_lower),
                "--template",
                "{{ .DialogID }}_{{ .MessageID }}_{{ lower .FileName }}",
            ],
            env=env,
            check=True,
        )
        low_files = non_part_files(out_lower, recursive=False)
        assert len(low_files) == 1
        assert re.fullmatch(r"(?:-100)?2001_11_my sample video\.mp4", low_files[0].name)
        assert sha256_file(low_files[0]) == sha_low

        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/12",
                "-d",
                str(out_upper),
                "--template",
                "{{ upper .FileName }}",
            ],
            env=env,
            check=True,
        )
        up_files = non_part_files(out_upper, recursive=False)
        assert len(up_files) == 1
        assert up_files[0].name == "UPPER_CASE.BIN"
        assert sha256_file(up_files[0]) == sha_up
