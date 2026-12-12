"""Tier 4 Scenario 07: Authenticated localhost HTTP range streaming, IDOR block, and sanitized headers."""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import MockChannel, MultiDcMockCluster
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

pytestmark = pytest.mark.tier4


def test_t4_s07_http_range_serve_auth_idor_sanitized_disposition_and_sigterm(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """E2E S07: 127.0.0.1 bind, 401 bearer rejection, IDOR block, 206 Range slices, sanitized Content-Disposition, SIGTERM."""
    with MultiDcMockCluster() as cluster:
        cluster.state.channels[9999] = MockChannel(
            id=9999,
            access_hash=888877776666,
            title="Forbidden Channel",
            username="forbiddenchan",
        )
        env = bootstrap_authenticated_cluster(runner, cluster)

        evil_name = 'report"\r\nX-Evil: 1.bin'
        mock_file, expected_sha = seed_file(
            cluster,
            file_id=40701,
            dc_id=2,
            size=512 * 1024,
            seed=701,
            chat_id=2001,
            msg_id=11,
            file_name=evil_name,
        )
        seed_file(
            cluster,
            file_id=40702,
            dc_id=2,
            size=64 * 1024,
            seed=702,
            chat_id=2001,
            msg_id=12,
            file_name="sibling_disallowed.bin",
        )
        seed_file(
            cluster,
            file_id=40703,
            dc_id=2,
            size=64 * 1024,
            seed=703,
            chat_id=9999,
            msg_id=11,
            file_name="other_peer_disallowed.bin",
        )

        with ServeHandle(runner, ["-u", "https://t.me/c/2001/11"], env=env) as srv:
            assert srv.base_url.startswith("http://127.0.0.1:")
            assert "0.0.0.0" not in srv.base_url
            assert srv.token is not None and len(srv.token) >= 8

            # Unauthenticated and wrong bearer rejected with 401.
            for route in ("/", "/2001/11"):
                st_no, _, _ = http_request(f"{srv.base_url}{route}")
                assert st_no == 401
                st_bad, _, _ = http_request(
                    f"{srv.base_url}{route}",
                    headers={"Authorization": "Bearer wrong-token-0000"},
                )
                assert st_bad == 401

            # Non-allowlisted sibling & cross-peer routes blocked (IDOR prevention).
            for idor_route in ("/2001/12", "/9999/11"):
                st_idor, _, _ = http_request(
                    f"{srv.base_url}{idor_route}",
                    headers=srv.auth_headers(),
                )
                assert st_idor in (403, 404), (
                    f"Expected IDOR block for {idor_route}, got {st_idor}"
                )

            # Full 200 GET verifies Accept-Ranges, SHA-256, and sanitized Content-Disposition.
            st_full, hdr_full, body_full = http_request(
                f"{srv.base_url}/2001/11",
                headers=srv.auth_headers(),
            )
            assert st_full == 200
            assert hdr_full.get("accept-ranges", "").lower() == "bytes"
            assert sha256_bytes(body_full) == expected_sha
            cd = hdr_full.get("content-disposition", "")
            assert "\r" not in cd and "\n" not in cd
            assert "x-evil" not in hdr_full and "x-evil" not in cd.lower()

            # Valid multi-offset 206 Range slices + 416 out-of-range.
            for start, end in ((0, 65_535), (262_144, 524_287)):
                st_r, hdr_r, body_r = http_request(
                    f"{srv.base_url}/2001/11",
                    headers=srv.auth_headers({"Range": f"bytes={start}-{end}"}),
                )
                assert st_r == 206
                assert (
                    hdr_r.get("content-range")
                    == f"bytes {start}-{end}/{len(mock_file.data)}"
                )
                assert body_r == mock_file.data[start : end + 1]

            for out_of_range in ("bytes=9999999-10000000", "bytes=99999999-"):
                st_416, _, _ = http_request(
                    f"{srv.base_url}/2001/11",
                    headers=srv.auth_headers({"Range": out_of_range}),
                )
                assert st_416 == 416, f"Expected 416 for {out_of_range}, got {st_416}"

        assert srv.result is not None
        assert srv.result.returncode == 143, (
            f"Expected SIGTERM exit 143, got {srv.result.returncode}:\n{srv.result.stderr}"
        )
        assert "panicked at" not in srv.result.stderr
