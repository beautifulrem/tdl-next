"""Feature F12 (Tier 2): Malformed `expr` / `text/template`, type mismatches, panic-free errors."""

from __future__ import annotations

import hashlib
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from harness.fixtures import write_media_file
from harness.mock_mtproto import MultiDcMockCluster
from helpers_m2 import seed_authenticated_env, seed_mock_media

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def test_f12_t2_rejects_malformed_template_syntax(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        seed_mock_media(cluster, file_id=12201, file_name="bad_tmpl.bin", size=4096, msg_id=11)

        out_dir = sandbox.workdir / "bad_tmpl_out"
        out_dir.mkdir(parents=True, exist_ok=True)
        for tmpl in (
            "{{ .DialogID",
            "{{ unknownFunc .FileName }}",
            "{{ .NonExistentField }}",
        ):
            res = runner.run(
                [
                    "dl",
                    "-u",
                    "https://t.me/testchannel/11",
                    "-d",
                    str(out_dir),
                    "--template",
                    tmpl,
                ],
                env=env,
            )
            assert res.returncode != 0, f"Expected template failure for {tmpl!r}"
            assert "panicked at" not in (res.stdout + res.stderr).lower()
            assert list(out_dir.iterdir()) == [], f"Unexpected leftover files for {tmpl!r}"


def test_f12_t2_rejects_malformed_expr_syntax_and_type_mismatch(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        seed_mock_media(cluster, file_id=12202, file_name="expr_err.bin", size=4096, msg_id=11)
        dummy_up, _ = write_media_file(sandbox.workdir / "dummy.bin", 1024, seed=5)

        bad_commands = [
            ["chat", "export", "-c", "testchannel", "-T", "id", "-i", "1,100", "-f", "Media.Size >"],
            ["chat", "export", "-c", "testchannel", "-T", "id", "-i", "1,100", "-f", "Media.Name"],
            ["up", "-p", str(dummy_up), "--caption", "123 + 456"],
            ["forward", "--from", "https://t.me/testchannel/10", "--to", "12345"],
        ]
        for args in bad_commands:
            res = runner.run(args, env=env)
            assert res.returncode != 0, f"Expected expr error for {args!r}"
            assert "panicked at" not in (res.stdout + res.stderr).lower()


def test_f12_t2_template_format_date_invalid_args_and_replace_odd_pairs_fail_cleanly(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        seed_mock_media(cluster, file_id=12203, file_name="date_err.bin", size=4096, msg_id=11)

        out_dir = sandbox.workdir / "bad_funcs_out"
        out_dir.mkdir(parents=True, exist_ok=True)
        for tmpl in (
            "{{ formatDate }}",
            '{{ formatDate 100 "2006" "extra" }}',
            '{{ replace .FileName "a" "b" "c" }}',
        ):
            res = runner.run(
                [
                    "dl",
                    "-u",
                    "https://t.me/testchannel/11",
                    "-d",
                    str(out_dir),
                    "--template",
                    tmpl,
                ],
                env=env,
            )
            assert res.returncode != 0, f"Expected non-zero exit for invalid template {tmpl!r}"
            assert "panicked at" not in (res.stdout + res.stderr).lower()


def test_f12_t2_template_filenamify_edge_cases(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        _, _, h_dots = seed_mock_media(
            cluster, file_id=12204, file_name="...", size=2048, seed=91, msg_id=11
        )
        _, _, h_spaces = seed_mock_media(
            cluster, file_id=12205, file_name="   ", size=2048, seed=92, msg_id=12
        )
        _, _, h_long = seed_mock_media(
            cluster, file_id=12206, file_name="a" * 100, size=2048, seed=93, msg_id=13
        )

        for mid, expected_sha in ((11, h_dots), (12, h_spaces), (13, h_long)):
            dl_dir = sandbox.workdir / f"fn_edge_{mid}"
            dl_dir.mkdir(parents=True, exist_ok=True)
            runner.run(
                [
                    "dl",
                    "-u",
                    f"https://t.me/testchannel/{mid}",
                    "-d",
                    str(dl_dir),
                    "--template",
                    "{{ filenamify .FileName }}",
                ],
                env=env,
            ).assert_ok()
            files = [p for p in dl_dir.iterdir() if p.is_file()]
            assert len(files) == 1
            assert files[0].name not in {"", ".", ".."}
            assert hashlib.sha256(files[0].read_bytes()).hexdigest() == expected_sha

        # >1 maxLength arg must fail cleanly or render deterministic fallback without panic
        extra_dir = sandbox.workdir / "fn_extra_arg"
        extra_dir.mkdir(parents=True, exist_ok=True)
        res = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/13",
                "-d",
                str(extra_dir),
                "--template",
                "{{ filenamify .FileName 10 20 }}",
            ],
            env=env,
        )
        assert "panicked at" not in (res.stdout + res.stderr).lower()
        if res.returncode == 0:
            files = [p for p in extra_dir.iterdir() if p.is_file()]
            assert len(files) == 1 and "invalid-MaxLength" in files[0].name


def test_f12_t2_expr_string_case_helpers_and_regex_matches(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        _, _, h11 = seed_mock_media(
            cluster,
            file_id=12207,
            file_name="Archive_V2.tar.gz",
            size=4096,
            seed=94,
            msg_id=11,
        )
        seed_mock_media(
            cluster,
            file_id=12208,
            file_name="readme.md",
            size=4096,
            seed=95,
            msg_id=12,
        )

        exp_out = sandbox.workdir / "regex_export.json"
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
                'Media.Name matches "^Archive_.*\\.gz$" && !(Media.Name contains "tmp")',
                "-o",
                str(exp_out),
            ],
            env=env,
        ).assert_ok()
        content = exp_out.read_text(encoding="utf-8")
        assert '"id": 11' in content or '"id":11' in content
        assert '"id": 12' not in content and '"id":12' not in content

        dl_dir = sandbox.workdir / "case_helpers"
        dl_dir.mkdir(parents=True, exist_ok=True)
        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "-d",
                str(dl_dir),
                "--template",
                '{{ snakecase "MyFileName" }}_{{ camelcase "my_file" }}_{{ kebabcase "MyFile" }}_{{ upper "ab" }}_{{ repeat "x" 3 }}',
            ],
            env=env,
        ).assert_ok()
        expected = dl_dir / "my_file_name_MyFile_my-file_AB_xxx"
        assert expected.is_file(), f"Expected {expected}, got {list(dl_dir.iterdir())}"
        assert hashlib.sha256(expected.read_bytes()).hexdigest() == h11


def test_f12_t2_expr_file_path_vs_inline_disambiguation_when_file_missing(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        res = runner.run(
            [
                "forward",
                "--from",
                "https://t.me/testchannel/10",
                "--to",
                "nonexistent_router.txt",
            ],
            env=env,
        )
        assert res.returncode != 0
        assert "panicked at" not in (res.stdout + res.stderr).lower()
