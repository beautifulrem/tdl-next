"""Feature F14 (Tier 2): Invalid URLs, corrupt/truncated JSON, wrong types, 2500-msg streaming."""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from harness.fixtures import write_chat_export_json, write_corrupted_file
from helpers_cluster import (
    assert_file_hashes,
    authenticated_cluster,
    seed_file,
    sha256_file,
)

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def test_f14_t2_rejects_malformed_and_non_telegram_urls(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    bad_urls = [
        "",
        "https://example.com/user/1",
        "https://t.me/c/2001",
        "https://t.me/testchannel/0",
        "https://t.me/testchannel/-5",
        "https://t.me/testchannel/notanint",
        "tg://resolve?domain=user",
    ]
    with authenticated_cluster(runner, pty=True) as (_cluster, env):
        dl_dir = sandbox.workdir / "bad_urls"
        dl_dir.mkdir(parents=True, exist_ok=True)

        for url in bad_urls:
            res = runner.run(["dl", "-u", url, "-d", str(dl_dir)], env=env)
            res.assert_exit(2)
            assert "panicked at" not in (res.stdout + res.stderr).lower()

        assert list(dl_dir.iterdir()) == []


@pytest.mark.parametrize(
    ("name", "content"),
    [
        (
            "truncated.json",
            b'{"id": 2001, "messages": [{"id": 11, "type": "message", "file": "a.bin"',
        ),
        ("corrupt.json", b"{corrupt\xff\xfe"),
        (
            "missing_id.json",
            b'{"messages": [{"id": 11, "type": "message", "file": "a.bin"}]}',
        ),
        ("zero_id.json", b'{"id": 0, "messages": []}'),
        (
            "string_id.json",
            b'{"id": "not_an_int", "messages": [{"id": 11, "type": "message", "file": "a.bin"}]}',
        ),
    ],
)
def test_f14_t2_rejects_invalid_chat_export(
    runner: TdlRunner, sandbox: Sandbox, name: str, content: bytes
) -> None:
    bad = write_corrupted_file(sandbox.workdir / name, content)
    out = sandbox.workdir / "out"
    with authenticated_cluster(runner, pty=True) as (_cluster, env):
        res = runner.run(["dl", "-f", str(bad), "-d", str(out)], env=env).assert_exit(2)
        assert res.stderr.strip()
        assert not any(out.rglob("*"))


def test_f14_t2_streams_large_2500_message_desktop_export(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with authenticated_cluster(runner, pty=True) as (cluster, env):
        _, h_first = seed_file(
            cluster,
            dc_id=1,
            file_id=14201,
            file_name="first.bin",
            size=2048,
            seed=121,
            msg_id=11,
        )
        _, h_last = seed_file(
            cluster,
            dc_id=1,
            file_id=14202,
            file_name="last.bin",
            size=2048,
            seed=122,
            msg_id=2500,
        )

        messages: list[dict[str, object]] = [
            {"id": 11, "type": "message", "file": "first.bin", "text": "start"},
        ]
        for mid in range(12, 2500):
            messages.append(
                {
                    "id": mid,
                    "type": "message" if mid % 5 != 0 else "service",
                    "text": f"entry {mid}",
                }
            )
        messages.append(
            {"id": 2500, "type": "message", "file": "last.bin", "text": "end"}
        )

        large_json = write_chat_export_json(
            sandbox.workdir / "large_result.json",
            chat_id=2001,
            desktop_format=True,
            messages=messages,
        )

        dl_dir = sandbox.workdir / "dl_large_stream"
        dl_dir.mkdir(parents=True, exist_ok=True)
        runner.run(
            ["dl", "-f", str(large_json), "-d", str(dl_dir)],
            env=env,
            timeout=30.0,
        ).assert_ok()

        files = [p for p in dl_dir.rglob("*") if p.is_file()]
        assert_file_hashes(files, [h_first, h_last])


def test_f14_t2_skips_negative_message_ids_and_non_message_types_in_json(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with authenticated_cluster(runner, pty=True) as (cluster, env):
        _, h_ok = seed_file(
            cluster,
            dc_id=1,
            file_id=14203,
            file_name="ok.bin",
            size=2048,
            seed=123,
            msg_id=11,
        )
        seed_file(
            cluster,
            dc_id=1,
            file_id=14204,
            file_name="service_ignored.bin",
            size=2048,
            seed=124,
            msg_id=99,
        )

        mixed_json = write_chat_export_json(
            sandbox.workdir / "mixed.json",
            chat_id=2001,
            desktop_format=False,
            messages=[
                {"id": -1, "type": "message", "file": "neg.bin"},
                {"id": 99, "type": "service", "file": "service_ignored.bin"},
                {"id": 11, "type": "message", "file": "ok.bin"},
            ],
        )

        dl_dir = sandbox.workdir / "dl_mixed"
        dl_dir.mkdir(parents=True, exist_ok=True)
        runner.run(
            ["dl", "-f", str(mixed_json), "-d", str(dl_dir)], env=env
        ).assert_ok()

        files = [p for p in dl_dir.rglob("*") if p.is_file()]
        assert len(files) == 1
        assert sha256_file(files[0]) == h_ok


def test_f14_t2_rejects_nonexistent_json_file_and_empty_inputs(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with authenticated_cluster(runner, pty=True) as (_cluster, env):
        missing_json = sandbox.workdir / "does_not_exist.json"
        res_missing = runner.run(["dl", "-f", str(missing_json)], env=env)
        res_missing.assert_exit(5)
        assert "panicked at" not in (res_missing.stdout + res_missing.stderr).lower()

        res_empty = runner.run(["dl"], env=env)
        res_empty.assert_exit(2)
        assert "panicked at" not in (res_empty.stdout + res_empty.stderr).lower()
