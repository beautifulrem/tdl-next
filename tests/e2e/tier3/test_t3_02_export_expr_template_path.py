"""Tier 3 Pair 2: Message URL/JSON Export + Native Filters + Safe Template + Path/Symlink Containment."""

from __future__ import annotations

import json
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import create_symlink_escape_fixture, write_chat_export_json
from harness.mock_dc_client import MockChannel, MockMessage, MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster, seed_file, sha256_file
from helpers_media import non_part_files

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier3


def test_t3_desktop_result_json_and_chat_export_filtered_to_template_dl(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """Desktop result.json and native `chat export` -> `dl --min-size -e --template` filter accurately."""
    out_desktop = sandbox.workdir / "out_desktop"
    out_export = sandbox.workdir / "out_export"
    out_desktop.mkdir(parents=True, exist_ok=True)
    out_export.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        env["TZ"] = "UTC"

        # 1700000100 UTC -> 2023-11-14
        _, sha_keep = seed_file(
            cluster,
            file_id=30201,
            dc_id=2,
            size=8192,
            seed=302,
            msg_id=11,
            file_name="keep:report?.bin",
            date=1700000100,
            text="valid report",
        )
        seed_file(
            cluster,
            file_id=30202,
            dc_id=2,
            size=1024,
            seed=303,
            msg_id=12,
            file_name="too_small.bin",
            date=1700000200,
            text="valid small",
        )
        seed_file(
            cluster,
            file_id=30203,
            dc_id=2,
            size=8192,
            seed=304,
            msg_id=13,
            file_name="skip_big.txt",
            date=1700000300,
            text="please skip me",
        )

        desktop_json = write_chat_export_json(
            sandbox.workdir / "result.json",
            chat_id=2001,
            desktop_format=True,
            messages=[
                {
                    "id": 10,
                    "type": "service",
                    "actor": "Admin",
                    "action": "create_channel",
                },
                {
                    "id": 11,
                    "type": "message",
                    "file": "files/keep:report?.bin",
                    "text": "valid report",
                },
            ],
        )
        tmpl = "{{ .MessageDate }}/{{ filenamify .FileName }}"

        runner.run(
            ["dl", "-f", str(desktop_json), "-d", str(out_desktop), "--template", tmpl],
            env=env,
            check=True,
        )
        desktop_files = non_part_files(out_desktop)
        assert len(desktop_files) == 1
        assert desktop_files[0].parent.name == "1700000100"
        assert desktop_files[0].resolve().is_relative_to(out_desktop.resolve())
        assert sha256_file(desktop_files[0]) == sha_keep

        exported_json = sandbox.workdir / "filtered_export.json"
        runner.run(
            [
                "chat",
                "export",
                "-c",
                "testchannel",
                "-T",
                "id",
                "-i",
                "11,13",
                "--with-content",
                "-o",
                str(exported_json),
            ],
            env=env,
            check=True,
        )
        exported_payload = json.loads(exported_json.read_text(encoding="utf-8"))
        assert {m["id"] for m in exported_payload["messages"]} == {11, 12, 13}

        runner.run(
            [
                "dl",
                "-f",
                str(exported_json),
                "-d",
                str(out_export),
                "--min-size",
                "4096",
                "-e",
                "txt",
                "--template",
                tmpl,
            ],
            env=env,
            check=True,
        )
        export_files = non_part_files(out_export)
        assert len(export_files) == 1
        assert export_files[0].parent.name == "1700000100"
        assert export_files[0].resolve().is_relative_to(out_export.resolve())
        assert sha256_file(export_files[0]) == sha_keep


def test_t3_malicious_filename_and_symlink_escape_contained_with_template(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """Path traversal in FileName and symlink targets in --template never write outside --dir."""
    out_dir = sandbox.workdir / "contained_dl"
    secret_file, _escape_link = create_symlink_escape_fixture(out_dir)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster,
            file_id=30204,
            dc_id=2,
            size=32_768,
            seed=305,
            msg_id=11,
            file_name="../../evil:?.bin",
        )

        for tmpl in ("{{ .DialogID }}/{{ .FileName }}", "escape_link/escape.bin"):
            res = runner.run(
                [
                    "dl",
                    "-u",
                    "https://t.me/c/2001/11",
                    "-d",
                    str(out_dir),
                    "--template",
                    tmpl,
                ],
                env=env,
                timeout=15.0,
            )
            assert res.returncode != 0, (
                f"Expected unsafe template {tmpl!r} to fail, got rc=0:\n{res.stdout}\n{res.stderr}"
            )
            assert "panicked at" not in (res.stdout + res.stderr).lower()

        assert secret_file.read_bytes() == b"OUTSIDE_SECRET_DO_NOT_OVERWRITE"
        outside_files = [p.name for p in secret_file.parent.iterdir()]
        assert outside_files == ["secret.txt"], (
            f"Symlink escape wrote outside: {outside_files}"
        )
        assert not (sandbox.workdir / "evil:?.bin").exists()
        assert not (sandbox.workdir / "evil__.bin").exists()
        assert not non_part_files(out_dir, recursive=True)

        # Sanitized template via `filenamify` succeeds and stays strictly contained inside out_dir.
        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "-d",
                str(out_dir),
                "--template",
                "{{ .DialogID }}/{{ filenamify .FileName }}",
            ],
            env=env,
            timeout=15.0,
            check=True,
        )
        written = non_part_files(out_dir, recursive=True)
        assert len(written) == 1, (
            f"Expected 1 sanitized file inside out_dir, got {written}"
        )
        p = written[0]
        assert p.resolve().is_relative_to(out_dir.resolve())
        assert p.parent == out_dir / "2001"
        assert ":" not in p.name and "?" not in p.name and ".." not in p.parts


def test_t3_comment_and_c_urls_with_rewrite_ext_and_skip_same(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """`?comment=` (via linked_chat_id) and `/c/` URLs support `--rewrite-ext` + `--skip-same`."""
    out_dir = sandbox.workdir / "comment_dl"
    out_dir.mkdir(parents=True, exist_ok=True)
    png_magic = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"

    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2001].linked_chat_id = 2002
        cluster.state.channels[2002] = MockChannel(
            id=2002,
            access_hash=333344445555,
            title="Linked Discussion",
            username="linkeddisc",
            megagroup=True,
            broadcast=False,
            participants=[cluster.state.self_user],
        )
        cluster.state.messages[2001] = [
            MockMessage(
                id=11,
                peer_channel_id=2001,
                peer_user_id=None,
                date=1700000100,
                text="Channel post 11",
            )
        ]
        _, sha_comment = seed_file(
            cluster,
            file_id=30205,
            dc_id=2,
            size=65_536,
            seed=306,
            chat_id=2002,
            msg_id=12,
            file_name="comment_img.bin",
            reply_to_msg_id=11,
            magic_prefix=png_magic,
        )
        _, sha_c = seed_file(
            cluster,
            file_id=30206,
            dc_id=2,
            size=65_536,
            seed=307,
            chat_id=2001,
            msg_id=13,
            file_name="c_img.bin",
            magic_prefix=png_magic,
        )
        env = bootstrap_authenticated_cluster(runner, cluster)
        cluster.state.audit_log.clear()

        urls = [
            "-u",
            "https://t.me/testchannel/11?comment=12",
            "-u",
            "https://t.me/c/2001/13",
        ]
        runner.run(
            ["dl", *urls, "--rewrite-ext", "-d", str(out_dir)],
            env=env,
            check=True,
        )

        assert any(
            e.rpc_name == "channels.getFullChannel" for e in cluster.state.audit_log
        )
        files = non_part_files(out_dir)
        assert len(files) == 2
        assert all(p.suffix.lower() == ".png" for p in files)
        assert {sha256_file(p) for p in files} == {sha_comment, sha_c}

        cluster.state.audit_log.clear()
        runner.run(
            ["dl", *urls, "--rewrite-ext", "--skip-same", "-d", str(out_dir)],
            env=env,
            check=True,
        )
        assert not any(
            e.rpc_name == "upload.getFile" for e in cluster.state.audit_log
        ), "Expected --skip-same to skip re-downloading post-rewrite .png files"
