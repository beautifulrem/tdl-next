"""Feature F13 (Tier 1): Path, symlink, TOCTOU & filename safety (benign paths)."""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from helpers_cluster import authenticated_cluster, seed_file, sha256_file

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1


@pytest.mark.parametrize(
    ("name", "seed", "create", "template", "relative"),
    [
        ("normal_doc.bin", 31, True, None, "2001_11_normal_doc.bin"),
        (
            "nested.bin",
            32,
            True,
            "{{ .DialogID }}/{{ .MessageID }}_{{ filenamify .FileName }}",
            "2001/11_nested.bin",
        ),
        ("auto_dir.bin", 33, False, None, "2001_11_auto_dir.bin"),
        ("测试 文件名 (v1).txt", 34, True, None, "2001_11_测试 文件名 (v1).txt"),
    ],
    ids=["normal", "nested-template", "missing-dir", "unicode"],
)
def test_f13_t1_download_creates_only_the_expected_path(
    runner: TdlRunner,
    sandbox: Sandbox,
    name: str,
    seed: int,
    create: bool,
    template: str | None,
    relative: str,
) -> None:
    dl_dir = sandbox.workdir / "a" / "b" / "downloads"
    if create:
        dl_dir.mkdir(parents=True)
    else:
        assert not dl_dir.exists()
    args = ["dl", "-u", "https://t.me/testchannel/11", "-d", str(dl_dir)]
    if template:
        args.extend(["--template", template])
    with authenticated_cluster(runner, pty=True) as (cluster, env):
        _, digest = seed_file(
            cluster,
            dc_id=1,
            file_id=13101,
            file_name=name,
            size=4096,
            seed=seed,
            mime_type="text/plain"
            if name.endswith(".txt")
            else "application/octet-stream",
        )
        runner.run(args, env=env).assert_ok()
        target = dl_dir / relative
        assert [p for p in dl_dir.rglob("*") if p.is_file()] == [target]
        assert target.resolve().is_relative_to(dl_dir.resolve())
        assert sha256_file(target) == digest


def test_f13_t1_skip_same_respects_rewrite_ext_and_containment(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with authenticated_cluster(runner, pty=True) as (cluster, env):
        _, sha_expected = seed_file(
            cluster,
            file_id=13105,
            dc_id=1,
            size=4096,
            seed=35,
            file_name="image.bin",
            mime_type="image/png",
            magic_prefix=b"\x89PNG\r\n\x1a\n",
        )
        dl_dir = sandbox.workdir / "rewrite_dl"
        dl_dir.mkdir()
        args = [
            "dl",
            "-u",
            "https://t.me/testchannel/11",
            "-d",
            str(dl_dir),
            "--rewrite-ext",
        ]
        runner.run(args, env=env).assert_ok()
        expected_png = dl_dir / "2001_11_image.png"
        assert expected_png.is_file()
        assert expected_png.resolve().is_relative_to(dl_dir.resolve())
        assert sha256_file(expected_png) == sha_expected
        cluster.clear_audit()
        runner.run([*args, "--skip-same"], env=env).assert_ok()
        assert "upload.getFile" not in cluster.state.rpc_names
        assert [p for p in dl_dir.rglob("*") if p.is_file()] == [expected_png]
        assert sha256_file(expected_png) == sha_expected
