from __future__ import annotations

import re
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import write_chat_export_json
from helpers_cluster import (
    assert_file_hashes,
    authenticated_cluster,
    seed_file,
    sha256_file,
)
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

    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster,
            file_id=19001,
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

    with authenticated_cluster(runner) as (cluster, env):
        _, sha1 = seed_file(
            cluster,
            file_id=19002,
            size=65_536,
            seed=61,
            msg_id=11,
            file_name="a.bin",
        )
        _, sha2 = seed_file(
            cluster,
            file_id=19003,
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

        assert_file_hashes(
            non_part_files(out_dir, recursive=False),
            [
                sha1,
                sha2,
            ],
        )


def test_f19_t1_include_and_exclude_ext_filters(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """-i/--include and -e/--exclude filter media downloads by file extension."""
    with authenticated_cluster(runner) as (cluster, env):
        _, sha_mp4 = seed_file(
            cluster,
            file_id=19004,
            size=65_536,
            seed=63,
            msg_id=11,
            file_name="video.mp4",
            mime_type="video/mp4",
        )
        _, sha_txt = seed_file(
            cluster,
            file_id=19005,
            size=32_768,
            seed=64,
            msg_id=12,
            file_name="notes.txt",
            mime_type="text/plain",
        )

        urls = ["-u", "https://t.me/c/2001/11", "-u", "https://t.me/c/2001/12"]
        for flag, suffix, expected in [
            ("-i", ".mp4", sha_mp4),
            ("--include", ".mp4", sha_mp4),
            ("-e", ".txt", sha_txt),
            ("--exclude", ".txt", sha_txt),
        ]:
            out = sandbox.workdir / f"out{flag}"
            out.mkdir()
            runner.run(["dl", *urls, flag, "mp4", "-d", str(out)], env=env, check=True)
            (file,) = non_part_files(out, recursive=False)
            assert file.suffix == suffix
            assert sha256_file(file) == expected


def test_f19_t1_group_album_auto_detects_all_items(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`dl --group` given one URL in an album downloads every item sharing grouped_id."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with authenticated_cluster(runner) as (cluster, env):
        expected_shas: list[str] = []
        for idx in range(3):
            _, sha = seed_file(
                cluster,
                file_id=19010 + idx,
                size=65_536,
                seed=70 + idx,
                msg_id=11 + idx,
                file_name=f"album_{idx}.jpg",
                mime_type="image/jpeg",
                grouped_id=9001,
            )
            expected_shas.append(sha)

        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "--group", "-d", str(out_dir)],
            env=env,
            check=True,
        )

        assert_file_hashes(non_part_files(out_dir, recursive=False), expected_shas)


def test_f19_t1_rewrite_ext_and_desc_order(runner: TdlRunner, sandbox: Sandbox) -> None:
    """--rewrite-ext corrects mismatched extensions alongside multi-message --desc download."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)
    png_magic = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"

    with authenticated_cluster(runner) as (cluster, env):
        digests: list[str] = []
        for i in range(2):
            _, sha = seed_file(
                cluster,
                file_id=19020 + i,
                size=65_536,
                seed=80 + i,
                msg_id=11 + i,
                file_name=f"pic{11 + i}.bin",
                magic_prefix=png_magic,
            )
            digests.append(sha)

        args = [
            "dl",
            "-u",
            "https://t.me/c/2001/11",
            "-u",
            "https://t.me/c/2001/12",
            "--rewrite-ext",
            "--desc",
            "-d",
            str(out_dir),
        ]
        preview = runner.run([*args, "--dry-run", "--json"], env=env, check=True).json()
        assert [item["message_id"] for item in preview["dry_run_items"]] == [12, 11]
        runner.run(args, env=env, check=True)

        files = non_part_files(out_dir, recursive=False)
        assert len(files) == 2
        assert all(f.suffix.lower() == ".png" for f in files)
        assert_file_hashes(files, digests)


def test_f19_t1_template_lower_and_upper_transforms(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`dl --template` supports `lower` and `upper` safe filename transforms."""
    with authenticated_cluster(runner) as (cluster, env):
        for index, (name, template, expected) in enumerate(
            [
                (
                    "My Sample Video.MP4",
                    "{{ .DialogID }}_{{ .MessageID }}_{{ lower .FileName }}",
                    r"(?:-100)?2001_11_my sample video\.mp4",
                ),
                ("upper_case.bin", "{{ upper .FileName }}", r"UPPER_CASE\.BIN"),
            ]
        ):
            mid = 11 + index
            out = sandbox.workdir / f"template_{mid}"
            out.mkdir()
            _, digest = seed_file(
                cluster,
                file_id=19030 + index,
                size=4096,
                seed=82 + index,
                msg_id=mid,
                file_name=name,
            )
            runner.run(
                [
                    "dl",
                    "-u",
                    f"https://t.me/testchannel/{mid}",
                    "-d",
                    str(out),
                    "--template",
                    template,
                ],
                env=env,
                check=True,
            )
            (file,) = non_part_files(out, recursive=False)
            assert re.fullmatch(expected, file.name)
            assert sha256_file(file) == digest
