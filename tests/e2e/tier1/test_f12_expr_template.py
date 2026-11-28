"""Feature F12 (Tier 1): Go `expr` & `text/template` compatibility across dl/chat/up/forward."""

from __future__ import annotations

import hashlib
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from harness.fixtures import write_media_file
from harness.mock_mtproto import MockChannel, MultiDcMockCluster
from helpers_m2 import seed_authenticated_env, seed_mock_media

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1


def test_f12_t1_dl_template_variables_and_string_funcs(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        _msg, _data, sha_expected = seed_mock_media(
            cluster,
            file_id=12101,
            file_name="My Sample Video.MP4",
            size=4096,
            seed=11,
            chat_id=2001,
            msg_id=11,
            date=1700000100,
            text="Demo Caption",
        )
        out_dir = sandbox.workdir / "dl_tmpl"
        out_dir.mkdir(parents=True, exist_ok=True)
        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "-d",
                str(out_dir),
                "--template",
                "{{ .DialogID }}_{{ .MessageID }}_{{ lower (replace .FileName ` ` `_`) }}",
            ],
            env=env,
        ).assert_ok()

        expected_file = out_dir / "2001_11_my_sample_video.mp4"
        assert expected_file.is_file(), f"Missing {expected_file}; dir={list(out_dir.iterdir())}"
        assert hashlib.sha256(expected_file.read_bytes()).hexdigest() == sha_expected


def test_f12_t1_dl_template_filenamify_and_format_date(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        env["TZ"] = "UTC"
        _msg, _data, sha_expected = seed_mock_media(
            cluster,
            file_id=12102,
            file_name="report:2026/Q1?.pdf",
            size=4096,
            seed=12,
            chat_id=2001,
            msg_id=11,
            date=1600000000,
        )
        out_dir = sandbox.workdir / "dl_date"
        out_dir.mkdir(parents=True, exist_ok=True)
        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "-d",
                str(out_dir),
                "--template",
                '{{ formatDate .MessageDate "2006-01-02" }}_{{ filenamify .FileName 20 }}',
            ],
            env=env,
        ).assert_ok()

        files = [p for p in out_dir.iterdir() if p.is_file()]
        assert len(files) == 1
        name = files[0].name
        assert name.startswith("2020-09-13_"), f"Unexpected formatted filename: {name!r}"
        suffix_part = name[len("2020-09-13_") :]
        assert len(suffix_part) <= 20
        for forbidden in (":", "/", "?"):
            assert forbidden not in name
        assert hashlib.sha256(files[0].read_bytes()).hexdigest() == sha_expected


def test_f12_t1_chat_ls_and_export_expr_filter(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2002] = MockChannel(
            id=2002,
            access_hash=555566667777,
            title="Beta Channel",
            username="betachannel",
            participants=[cluster.state.self_user],
        )
        seed_mock_media(
            cluster,
            file_id=12103,
            file_name="keep.zip",
            size=8192,
            seed=13,
            chat_id=2001,
            msg_id=11,
        )
        seed_mock_media(
            cluster,
            file_id=12104,
            file_name="skip.txt",
            size=128,
            seed=14,
            chat_id=2001,
            msg_id=12,
        )
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)

        ls_res = runner.run(
            ["chat", "ls", "-o", "json", "-f", 'Username == "testchannel"'],
            env=env,
        ).assert_ok()
        assert "testchannel" in ls_res.stdout
        assert "betachannel" not in ls_res.stdout

        exp_path = sandbox.workdir / "filtered_export.json"
        runner.run(
            [
                "chat",
                "export",
                "-c",
                "testchannel",
                "-T",
                "id",
                "-i",
                "1,100",
                "-f",
                'Media.Name endsWith ".zip" && Media.Size > 1024',
                "-o",
                str(exp_path),
            ],
            env=env,
        ).assert_ok()
        exported = exp_path.read_text(encoding="utf-8")
        assert '"id": 11' in exported or '"id":11' in exported
        assert '"id": 12' not in exported and '"id":12' not in exported


def test_f12_t1_expr_field_introspection_dash_across_commands(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        seed_mock_media(cluster, file_id=12105, file_name="dummy.bin", size=4096, msg_id=11)
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        dummy_in, _ = write_media_file(sandbox.workdir / "in.bin", 1024, seed=1)

        cases = [
            (["chat", "ls", "-f", "-"], ("ID", "VisibleName")),
            (["chat", "export", "-f", "-"], ("ID", "Media")),
            (["up", "-p", str(dummy_in), "--to", "-"], ("FileName", "MIME")),
            (["up", "-p", str(dummy_in), "--caption", "-"], ("FileName", "FileExt")),
            (["forward", "--from", "https://t.me/testchannel/11", "--to", "-"], ("From", "Message")),
            (["forward", "--from", "https://t.me/testchannel/11", "--edit", "-"], ("From", "Message")),
        ]
        for args, expected_tokens in cases:
            res = runner.run(args, env=env).assert_ok()
            for tok in expected_tokens:
                assert tok in res.stdout, f"Missing {tok!r} in `{args}` output:\n{res.stdout}"


def test_f12_t1_up_to_router_and_caption_expr_file_and_inline(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        clip_path, _ = write_media_file(sandbox.workdir / "clip.mp4", 8192, seed=21)
        router_file = sandbox.workdir / "up_router.expr"
        router_file.write_text('FileExt == ".mp4" ? "testchannel" : ""', encoding="utf-8")

        runner.run(
            [
                "up",
                "-p",
                str(clip_path),
                "--to",
                str(router_file),
                "--caption",
                'FileName + " [" + FileExt + "]"',
            ],
            env=env,
        ).assert_ok()

        assert len(cluster.state.sent_media) >= 1


def test_f12_t1_forward_to_router_and_edit_html_expr(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        runner.run(
            [
                "forward",
                "--from",
                "https://t.me/testchannel/10",
                "--to",
                'Message.Message contains "Hello" ? { Peer: "testchannel", Thread: 4 } : ""',
                "--edit",
                'Message.Message + " <b>fwd</b>"',
            ],
            env=env,
        ).assert_ok()

        assert len(cluster.state.sent_media) + len(cluster.state.forwarded_messages) >= 1
