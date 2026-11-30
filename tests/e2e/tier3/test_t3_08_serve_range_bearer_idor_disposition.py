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


@pytest.mark.feature("F19", "F23")
def test_t3_serve_multi_file_bearer_auth_idor_block_and_range_206_416(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """`dl --serve` binds 127.0.0.1, requires bearer auth, blocks IDOR, and serves 200/206/416 ranges."""
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        mock_11, sha_11 = seed_file(
            cluster,
            file_id=30801,
            dc_id=2,
            size=256 * 1024,
            seed=370,
            chat_id=2001,
            msg_id=11,
            file_name="serve_allowed.bin",
        )
        seed_file(
            cluster,
            file_id=30802,
            dc_id=2,
            size=64 * 1024,
            seed=371,
            chat_id=2001,
            msg_id=12,
            file_name="serve_sibling_blocked.bin",
        )

        with ServeHandle(runner, ["-u", "https://t.me/c/2001/11"], env=env) as srv:
            assert srv.base_url.startswith("http://127.0.0.1:")
            assert "0.0.0.0" not in srv.base_url
            assert srv.token is not None and len(srv.token) >= 8

            for path in ("/", "/2001/11"):
                st_unauth, _, _ = http_request(f"{srv.base_url}{path}")
                assert st_unauth == 401
                st_bad, _, _ = http_request(
                    f"{srv.base_url}{path}",
                    headers={"Authorization": "Bearer wrong-token-value-1234"},
                )
                assert st_bad == 401

            st_idor, _, _ = http_request(
                f"{srv.base_url}/2001/12",
                headers=srv.auth_headers(),
            )
            assert st_idor in (403, 404), f"Expected IDOR block 403/404, got {st_idor}"

            st_full, hdr_full, body_full = http_request(
                f"{srv.base_url}/2001/11",
                headers=srv.auth_headers(),
            )
            assert st_full == 200
            assert hdr_full.get("accept-ranges", "").lower() == "bytes"
            assert sha256_bytes(body_full) == sha_11

            st_206, hdr_206, body_206 = http_request(
                f"{srv.base_url}/2001/11",
                headers=srv.auth_headers({"Range": "bytes=4096-16383"}),
            )
            assert st_206 == 206
            assert hdr_206.get("content-range") == f"bytes 4096-16383/{len(mock_11.data)}"
            assert body_206 == mock_11.data[4096:16384]

            st_416, _, _ = http_request(
                f"{srv.base_url}/2001/11",
                headers=srv.auth_headers({"Range": "bytes=99999999-"}),
            )
            assert st_416 == 416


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
