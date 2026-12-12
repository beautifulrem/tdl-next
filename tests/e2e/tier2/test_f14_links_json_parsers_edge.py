"""Feature F14 (Tier 2): Invalid URLs, corrupt/truncated JSON, wrong types, 2500-msg streaming."""

from __future__ import annotations

import hashlib
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import write_chat_export_json, write_corrupted_file
from harness.mock_dc_client import MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster
from helpers_state import seed_mock_media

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
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        dl_dir = sandbox.workdir / "bad_urls"
        dl_dir.mkdir(parents=True, exist_ok=True)

        for url in bad_urls:
            res = runner.run(["dl", "-u", url, "-d", str(dl_dir)], env=env)
            assert res.returncode != 0, f"Expected invalid URL {url!r} to fail"
            assert "panicked at" not in (res.stdout + res.stderr).lower()

        assert list(dl_dir.iterdir()) == []


def test_f14_t2_rejects_truncated_and_corrupt_json_export_files(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    truncated = write_corrupted_file(
        sandbox.workdir / "truncated.json",
        b'{"id": 2001, "messages": [{"id": 11, "type": "message", "file": "a.bin"',
    )
    corrupt = write_corrupted_file(
        sandbox.workdir / "corrupt.json",
        b"{corrupt\xff\xfe",
    )
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        for bad_file in (truncated, corrupt):
            res = runner.run(
                ["dl", "-f", str(bad_file), "-d", str(sandbox.workdir / "out")],
                env=env,
            )
            assert res.returncode != 0, f"Expected failure on {bad_file}"
            assert "panicked at" not in (res.stdout + res.stderr).lower()


def test_f14_t2_rejects_json_with_missing_or_wrong_type_chat_id_without_panic(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    payloads = [
        (
            "missing_id.json",
            b'{"messages": [{"id": 11, "type": "message", "file": "a.bin"}]}',
        ),
        ("zero_id.json", b'{"id": 0, "messages": []}'),
        (
            "string_id.json",
            b'{"id": "not_an_int", "messages": [{"id": 11, "type": "message", "file": "a.bin"}]}',
        ),
    ]
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        for name, content in payloads:
            bad = write_corrupted_file(sandbox.workdir / name, content)
            res = runner.run(
                ["dl", "-f", str(bad), "-d", str(sandbox.workdir / "out_bad_id")],
                env=env,
            )
            assert res.returncode != 0, f"Expected error for {name}"
            assert "panicked at" not in (res.stdout + res.stderr).lower()


def test_f14_t2_streams_large_2500_message_desktop_export(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        _, _, h_first = seed_mock_media(
            cluster,
            file_id=14201,
            file_name="first.bin",
            size=2048,
            seed=121,
            msg_id=11,
        )
        _, _, h_last = seed_mock_media(
            cluster,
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
        actual_hashes = {hashlib.sha256(p.read_bytes()).hexdigest() for p in files}
        assert actual_hashes == {h_first, h_last}


def test_f14_t2_skips_negative_message_ids_and_non_message_types_in_json(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        _, _, h_ok = seed_mock_media(
            cluster, file_id=14203, file_name="ok.bin", size=2048, seed=123, msg_id=11
        )
        seed_mock_media(
            cluster,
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
        assert hashlib.sha256(files[0].read_bytes()).hexdigest() == h_ok


def test_f14_t2_rejects_nonexistent_json_file_and_empty_inputs(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)

        missing_json = sandbox.workdir / "does_not_exist.json"
        res_missing = runner.run(["dl", "-f", str(missing_json)], env=env)
        assert res_missing.returncode != 0
        assert "panicked at" not in (res_missing.stdout + res_missing.stderr).lower()

        res_empty = runner.run(["dl"], env=env)
        assert res_empty.returncode != 0
        assert "panicked at" not in (res_empty.stdout + res_empty.stderr).lower()
