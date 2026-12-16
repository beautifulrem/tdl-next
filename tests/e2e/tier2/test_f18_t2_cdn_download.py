from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import FaultRule
from helpers_cluster import (
    ServeHandle,
    assert_cdn_route,
    authenticated_cluster,
    download_seeded_file,
    http_request,
    seed_file,
    sha256_bytes,
)

if TYPE_CHECKING:
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


@pytest.mark.parametrize(
    ("takeout", "serve"), [(False, False), (True, False), (False, True), (True, True)]
)
def test_f18_t2_corrupted_file_hash_triggers_master_dc_fallback(
    runner: TdlRunner, takeout: bool, serve: bool
) -> None:
    """Corrupted CDN FileHash digests are rejected and fall back to master DC upload.getFile."""
    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster,
            file_id=18101,
            size=512 * 1024,
            seed=130,
            file_name="cdn_corrupt.bin",
            cdn_enabled=True,
            cdn_corrupt_hash=True,
        )
        cluster.clear_audit()

        flags = ["--takeout"] if takeout else []
        if serve:
            with ServeHandle(
                runner, ["-u", "https://t.me/c/2001/11", *flags], env=env
            ) as srv:
                status, _, body = http_request(
                    f"{srv.base_url}/2001/11", headers=srv.auth_headers()
                )
                assert status == 200
                assert sha256_bytes(body) == expected_sha
        else:
            download_seeded_file(runner, env, expected_sha, *flags)

        assert_cdn_route(cluster, fallback=True, takeout=takeout)


def test_f18_t2_repeated_cdn_reupload_needed_recovers(runner: TdlRunner) -> None:
    """Repeated upload.cdnFileReuploadNeeded responses recover cleanly with valid SHA-256."""
    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster,
            file_id=18102,
            size=256 * 1024,
            seed=131,
            file_name="cdn_reup2.bin",
            cdn_enabled=True,
        )
        cluster.faults.inject_cdn_reupload_needed(times=2)
        cluster.clear_audit()

        download_seeded_file(runner, env, expected_sha, timeout=20)
        history = cluster.faults.triggered_history
        assert (
            sum("upload.getCdnFile@203:cdn_reupload_needed:" in h for h in history) >= 2
        ), f"Expected >=2 cdn_reupload_needed triggers, got {history}"
        assert_cdn_route(cluster, fallback=False, reuploads=2)


def test_f18_t2_file_token_invalid_falls_back_to_master_dc(runner: TdlRunner) -> None:
    """FILE_TOKEN_INVALID on upload.getCdnFile triggers master-DC fallback and succeeds."""
    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster,
            file_id=18103,
            size=256 * 1024,
            seed=132,
            file_name="cdn_tok.bin",
            cdn_enabled=True,
        )
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="upload.getCdnFile",
                action="rpc_error",
                error_code=400,
                error_message="FILE_TOKEN_INVALID",
                remaining=None,
            )
        )
        cluster.clear_audit()

        download_seeded_file(runner, env, expected_sha, timeout=20)
        history = cluster.faults.triggered_history
        assert any(
            "upload.getCdnFile@203:rpc_error:FILE_TOKEN_INVALID" in h for h in history
        ), f"Expected FILE_TOKEN_INVALID on CDN DC203, got {history}"
        assert_cdn_route(cluster, fallback=True)


def test_f18_t2_cdn_tcp_reset_and_flood_wait_recover(runner: TdlRunner) -> None:
    """CDN DC203 recovers from transient TCP reset and FLOOD_WAIT_1 without corruption."""
    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster,
            file_id=18104,
            size=512 * 1024,
            seed=133,
            file_name="cdn_net.bin",
            cdn_enabled=True,
        )
        cluster.faults.inject_tcp_reset("upload.getCdnFile", dc_id=203, times=1)
        cluster.faults.inject_flood_wait("upload.getCdnFile", seconds=1, times=1)
        cluster.clear_audit()

        download_seeded_file(runner, env, expected_sha, timeout=20)
        history = cluster.faults.triggered_history
        assert any("upload.getCdnFile@203:tcp_reset:" in h for h in history), (
            f"Expected tcp_reset on CDN DC203, got {history}"
        )
        assert any(
            "upload.getCdnFile@203:rpc_error:FLOOD_WAIT_1" in h for h in history
        ), f"Expected FLOOD_WAIT_1 on CDN DC203, got {history}"
        assert_cdn_route(cluster, fallback=False)
