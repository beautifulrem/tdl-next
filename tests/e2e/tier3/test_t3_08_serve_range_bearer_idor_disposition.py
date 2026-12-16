"""Tier 3 Pair 8: Download + `--serve` Localhost HTTP Range + Bearer Auth + IDOR Allowlist + Sanitized Content-Disposition."""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from helpers_cluster import (
    ServeHandle,
    authenticated_cluster,
    http_request,
    seed_file,
    sha256_bytes,
)

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier3


def test_t3_serve_sanitizes_content_disposition_with_takeout_stream(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """`dl --serve --takeout` sanitizes CR/LF header injection in Content-Disposition and completes takeout."""
    evil_name = 'evil"\r\nX-Injected: pwn\r\n.bin'

    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster,
            file_id=30803,
            size=128 * 1024,
            seed=372,
            file_name=evil_name,
        )
        cluster.clear_audit()

        with ServeHandle(
            runner, ["-u", "https://t.me/c/2001/11", "--takeout"], env=env
        ) as srv:
            status, headers, body = http_request(
                f"{srv.base_url}/2001/11",
                headers=srv.auth_headers(),
            )
            assert status == 200
            assert sha256_bytes(body) == expected_sha
            assert "x-injected" not in headers
            cd = headers.get("content-disposition", "")
            assert "\r" not in cd and "\n" not in cd
            assert "x-injected" not in cd.lower()

        assert "account.initTakeoutSession" in cluster.state.rpc_names
        assert any(
            e.takeout_id is not None for e in cluster.state.rpc_calls("upload.getFile")
        )
        assert "account.finishTakeoutSession" in cluster.state.rpc_names
