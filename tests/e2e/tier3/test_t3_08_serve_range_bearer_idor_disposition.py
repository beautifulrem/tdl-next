"""Tier 3 Pair 8: Download + `--serve` Localhost HTTP Range + Bearer Auth + IDOR Allowlist + Sanitized Content-Disposition."""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import MultiDcMockCluster
from helpers_cluster import (
    ServeHandle,
    bootstrap_authenticated_cluster,
    http_request,
    seed_file,
    sha256_bytes,
)

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier3


@pytest.mark.feature("F13", "F17", "F19", "F23")
def test_t3_serve_sanitizes_content_disposition_with_takeout_stream(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """`dl --serve --takeout` sanitizes CR/LF header injection in Content-Disposition and completes takeout."""
    evil_name = 'evil"\r\nX-Injected: pwn\r\n.bin'

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=30803,
            dc_id=2,
            size=128 * 1024,
            seed=372,
            chat_id=2001,
            msg_id=11,
            file_name=evil_name,
        )
        cluster.state.audit_log.clear()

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

        assert any(
            e.rpc_name == "account.initTakeoutSession" for e in cluster.state.audit_log
        )
        assert any(
            e.rpc_name == "upload.getFile" and e.takeout_id is not None
            for e in cluster.state.audit_log
        )
        assert any(
            e.rpc_name == "account.finishTakeoutSession" for e in cluster.state.audit_log
        )
