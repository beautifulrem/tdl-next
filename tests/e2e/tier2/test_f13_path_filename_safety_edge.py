"""Feature F13 (Tier 2): Path traversal, symlink escape, reserved/null/overlong filenames."""

from __future__ import annotations

import hashlib
import os
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import create_symlink_escape_fixture
from harness.mock_dc_client import MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster
from helpers_state import seed_mock_media

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def test_f13_t2_rejects_dotdot_traversal_in_template(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        seed_mock_media(
            cluster, file_id=13201, file_name="doc.bin", size=4096, msg_id=11
        )

        dl_dir = sandbox.workdir / "contained"
        dl_dir.mkdir(parents=True, exist_ok=True)
        outside_secret = sandbox.workdir / "secret.txt"
        outside_secret.write_bytes(b"KEEP")

        for tmpl in ("../secret.txt", "../../outside/evil"):
            res = runner.run(
                [
                    "dl",
                    "-u",
                    "https://t.me/testchannel/11",
                    "-d",
                    str(dl_dir),
                    "--template",
                    tmpl,
                ],
                env=env,
            )
            assert res.returncode != 0, (
                f"Expected traversal template {tmpl!r} to be rejected"
            )
            assert "panicked at" not in res.stderr.lower()
            assert outside_secret.read_bytes() == b"KEEP"
            assert not (sandbox.workdir / "outside").exists()


def test_f13_t2_rejects_dotdot_and_slash_in_raw_filename_template(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        seed_mock_media(
            cluster,
            file_id=13202,
            file_name="../../escaped.bin",
            size=4096,
            msg_id=11,
        )

        dl_dir = sandbox.workdir / "sub" / "contained"
        dl_dir.mkdir(parents=True, exist_ok=True)
        res = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "-d",
                str(dl_dir),
                "--template",
                "{{ .FileName }}",
            ],
            env=env,
        )
        res.assert_exit(5)
        assert "panicked at" not in (res.stdout + res.stderr).lower()
        assert not (sandbox.workdir / "escaped.bin").exists()
        assert not (sandbox.workdir / "sub" / "escaped.bin").exists()
        assert not list(sandbox.workdir.glob("*.part"))
        assert not list(dl_dir.rglob("*"))


def test_f13_t2_rejects_absolute_path_in_template_output(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        seed_mock_media(
            cluster, file_id=13203, file_name="abs.bin", size=4096, msg_id=11
        )

        dl_dir = sandbox.workdir / "abs_contained"
        dl_dir.mkdir(parents=True, exist_ok=True)
        abs_target = sandbox.workdir / "abs_pwn.bin"

        res = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "-d",
                str(dl_dir),
                "--template",
                str(abs_target),
            ],
            env=env,
        )
        res.assert_exit(5)
        assert "panicked at" not in (res.stdout + res.stderr).lower()
        assert not abs_target.exists(), "Absolute path template escaped --dir"
        assert not list(dl_dir.rglob("*"))


def test_f13_t2_rejects_symlink_escape_directory_and_file(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        seed_mock_media(
            cluster, file_id=13204, file_name="evil.bin", size=4096, msg_id=11
        )

        dl_dir = sandbox.workdir / "sym_dl"
        secret_file, escape_link = create_symlink_escape_fixture(dl_dir)

        res_dir = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "-d",
                str(dl_dir),
                "--template",
                f"{escape_link.name}/secret.txt",
            ],
            env=env,
        )
        res_dir.assert_exit(5)
        res_dir_combined = (res_dir.stdout + res_dir.stderr).lower()
        assert "panicked at" not in res_dir_combined
        assert "symlink" in res_dir_combined, (
            f"Expected symlink rejection for directory escape, got:\n{res_dir_combined}"
        )
        assert secret_file.read_bytes() == b"OUTSIDE_SECRET_DO_NOT_OVERWRITE"

        file_link = dl_dir / "2001_11_evil.bin"
        os.symlink(secret_file, file_link)
        # Pass --overwrite so rejection must come from symlink validation, not existing-file refusal.
        res_file = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "-d",
                str(dl_dir),
                "--overwrite",
            ],
            env=env,
        )
        res_file.assert_exit(5)
        res_file_combined = (res_file.stdout + res_file.stderr).lower()
        assert "panicked at" not in res_file_combined
        assert "symlink" in res_file_combined, (
            f"Expected symlink rejection for destination file symlink, got:\n{res_file_combined}"
        )
        assert secret_file.read_bytes() == b"OUTSIDE_SECRET_DO_NOT_OVERWRITE"


def test_f13_t2_sanitizes_windows_reserved_chars_and_device_names(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    cases = [
        (11, 13205, 'a<b>c:d"e/f\\g|h?i*j.txt', 101),
        (12, 13206, "CON.txt", 102),
        (13, 13207, "NUL", 103),
        (14, 13208, "PRN", 104),
    ]
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        expected: dict[int, str] = {}
        for mid, fid, fname, seed in cases:
            _, _, sha = seed_mock_media(
                cluster, file_id=fid, file_name=fname, size=2048, seed=seed, msg_id=mid
            )
            expected[mid] = sha

        for mid, expected_sha in expected.items():
            dl_dir = sandbox.workdir / f"win_san_{mid}"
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

            files = [p for p in dl_dir.rglob("*") if p.is_file()]
            assert len(files) == 1
            name = files[0].name
            for ch in '<>:"/\\|?*':
                assert ch not in name, f"Unsanitized char {ch!r} in {name!r}"
            stem = files[0].stem.upper()
            assert stem not in {
                "CON",
                "PRN",
                "AUX",
                "NUL",
                "COM1",
                "LPT1",
            }, f"Reserved device name not sanitized: {name!r}"
            assert hashlib.sha256(files[0].read_bytes()).hexdigest() == expected_sha


def test_f13_t2_handles_null_bytes_trailing_dots_and_overlong_filenames(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    cases = [
        (11, 13208, "bad\x00name.bin", 111),
        (12, 13209, "trailing... ", 112),
        (13, 13210, ("x" * 320) + ".bin", 113),
        (14, 13211, ("中" * 82) + ".bin", 114),
    ]
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        expected_hashes: dict[int, str] = {}
        for mid, fid, fname, seed in cases:
            _, _, sha = seed_mock_media(
                cluster, file_id=fid, file_name=fname, size=2048, seed=seed, msg_id=mid
            )
            expected_hashes[mid] = sha

        # A mixed batch where only one item overruns must still plan both.
        preview = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/13,https://t.me/testchannel/14",
                "-d",
                str(sandbox.workdir / "preview"),
                "--dry-run",
                "--json",
            ],
            env=env,
            check=True,
        ).json()
        assert preview["dry_run_count"] == 2

        for mid, _, _, _ in cases:
            dl_dir = sandbox.workdir / f"edge_fn_{mid}"
            dl_dir.mkdir(parents=True, exist_ok=True)
            res = runner.run(
                ["dl", "-u", f"https://t.me/testchannel/{mid}", "-d", str(dl_dir)],
                env=env,
            )
            combined = res.stdout + res.stderr
            assert "panicked at" not in combined.lower()
            res.assert_ok()

            downloaded = [
                p
                for p in dl_dir.rglob("*")
                if p.is_file() and not p.name.endswith(".part")
            ]
            assert len(downloaded) == 1, (
                f"Expected 1 downloaded file for msg {mid}, got {downloaded}"
            )
            assert downloaded[0].resolve().is_relative_to(dl_dir.resolve())
            fname = downloaded[0].name
            assert "\x00" not in fname
            assert len(fname.encode("utf-8")) <= 255
            assert not fname.endswith((".", " "))
            if mid == 14:
                # The default template's numeric prefix must survive the 255-byte clamp.
                assert fname.startswith("2001_14_") and fname.endswith(".bin")
            assert (
                hashlib.sha256(downloaded[0].read_bytes()).hexdigest()
                == expected_hashes[mid]
            )

        raw_dir = sandbox.workdir / "edge_fn_raw_nul"
        raw_dir.mkdir(parents=True, exist_ok=True)
        res_raw = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "-d",
                str(raw_dir),
                "--template",
                "{{ .FileName }}",
            ],
            env=env,
        )
        res_raw.assert_exit(5)
        assert "panicked at" not in (res_raw.stdout + res_raw.stderr).lower()
        assert not list(raw_dir.rglob("*"))


def test_f13_t2_rejects_malformed_template_syntax(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        seed_mock_media(
            cluster, file_id=12201, file_name="bad_tmpl.bin", size=4096, msg_id=11
        )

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
            assert list(out_dir.iterdir()) == [], (
                f"Unexpected leftover files for {tmpl!r}"
            )


def test_f13_t2_template_filenamify_edge_cases(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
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
