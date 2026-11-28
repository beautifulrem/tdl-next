from __future__ import annotations

from typing import TYPE_CHECKING

import pytest
from harness.mock_mtproto import MockChannel, MultiDcMockCluster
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

pytestmark = pytest.mark.tier2


def test_f23_t2_unauthenticated_and_wrong_bearer_token_return_401(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Missing or incorrect bearer token is rejected with 401 Unauthorized on / and media routes."""
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster,
            file_id=23101,
            dc_id=2,
            size=32_768,
            seed=280,
            chat_id=2001,
            msg_id=11,
            file_name="auth_req.bin",
        )

        with ServeHandle(runner, ["-u", "https://t.me/c/2001/11"], env=env) as srv:
            for path in ("/", "/2001/11"):
                st_no_auth, _, _ = http_request(f"{srv.base_url}{path}")
                assert st_no_auth == 401

                st_bad_auth, _, _ = http_request(
                    f"{srv.base_url}{path}",
                    headers={"Authorization": "Bearer definitely-wrong-token-0000"},
                )
                assert st_bad_auth == 401


def test_f23_t2_strict_allowlist_blocks_idor(runner: TdlRunner, sandbox: Sandbox) -> None:
    """Only allowlisted peer/message pairs are served; non-allowlisted peer/msg IDOR returns 403/404."""
    with MultiDcMockCluster() as cluster:
        cluster.state.channels[9999] = MockChannel(
            id=9999,
            access_hash=888877776666,
            title="Secret Channel",
            username="secretchan",
        )
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster,
            file_id=23102,
            dc_id=2,
            size=16_384,
            seed=281,
            chat_id=2001,
            msg_id=11,
            file_name="allowed.bin",
        )
        seed_file(
            cluster,
            file_id=23103,
            dc_id=2,
            size=16_384,
            seed=282,
            chat_id=2001,
            msg_id=12,
            file_name="sibling_disallowed.bin",
        )
        seed_file(
            cluster,
            file_id=23104,
            dc_id=2,
            size=16_384,
            seed=283,
            chat_id=9999,
            msg_id=11,
            file_name="other_peer_disallowed.bin",
        )

        with ServeHandle(runner, ["-u", "https://t.me/c/2001/11"], env=env) as srv:
            st_ok, _, _ = http_request(
                f"{srv.base_url}/2001/11",
                headers=srv.auth_headers(),
            )
            assert st_ok == 200

            for forbidden_path in ("/2001/12", "/9999/11"):
                st_idor, _, _ = http_request(
                    f"{srv.base_url}{forbidden_path}",
                    headers=srv.auth_headers(),
                )
                assert st_idor in (403, 404), (
                    f"Expected IDOR block (403/404) for {forbidden_path}, got {st_idor}"
                )


def test_f23_t2_content_disposition_injection_sanitized(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Malicious filename quotes, CR/LF, and header injections in Content-Disposition are sanitized."""
    evil_name = 'evil"; filename="pwn.exe\r\nX-Inject: 1'

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster,
            file_id=23105,
            dc_id=2,
            size=16_384,
            seed=284,
            chat_id=2001,
            msg_id=11,
            file_name=evil_name,
        )

        with ServeHandle(runner, ["-u", "https://t.me/c/2001/11"], env=env) as srv:
            status, headers, _body = http_request(
                f"{srv.base_url}/2001/11",
                headers=srv.auth_headers(),
            )
            assert status == 200
            cd = headers.get("content-disposition", "")
            assert "\r" not in cd
            assert "\n" not in cd
            assert "x-inject" not in headers
            assert "x-inject" not in cd.lower()
            assert 'evil"; filename="pwn.exe' not in cd
            assert cd.lower().count("filename=") <= 1


def test_f23_t2_cache_key_peer_msg_no_collision(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Cache keys by (peer_id, msg_id) rather than naive concatenation (Go 200+111 vs 2001+11)."""
    with MultiDcMockCluster() as cluster:
        cluster.state.channels[200] = MockChannel(
            id=200,
            access_hash=333344445555,
            title="Channel 200",
            username="chan200",
        )
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, sha_200 = seed_file(
            cluster,
            file_id=23106,
            dc_id=2,
            size=32_768,
            seed=285,
            chat_id=200,
            msg_id=111,
            file_name="p200.bin",
        )
        _, sha_2001 = seed_file(
            cluster,
            file_id=23107,
            dc_id=2,
            size=32_768,
            seed=286,
            chat_id=2001,
            msg_id=11,
            file_name="p2001.bin",
        )
        assert sha_200 != sha_2001

        with ServeHandle(
            runner,
            ["-u", "https://t.me/c/200/111", "-u", "https://t.me/c/2001/11"],
            env=env,
        ) as srv:
            st1, _, body1 = http_request(
                f"{srv.base_url}/200/111",
                headers=srv.auth_headers(),
            )
            st2, _, body2 = http_request(
                f"{srv.base_url}/2001/11",
                headers=srv.auth_headers(),
            )
            assert st1 == 200 and st2 == 200
            assert sha256_bytes(body1) == sha_200
            assert sha256_bytes(body2) == sha_2001


def test_f23_t2_unsatisfiable_range_416_and_loopback_bind(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Unsatisfiable Range requests return 416 without crashing, and serve binds loopback only."""
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=23108,
            dc_id=2,
            size=65_536,
            seed=287,
            chat_id=2001,
            msg_id=11,
            file_name="range416.bin",
        )

        with ServeHandle(runner, ["-u", "https://t.me/c/2001/11"], env=env) as srv:
            assert "0.0.0.0" not in srv.stdout_text
            assert "0.0.0.0" not in srv.stderr_text

            st_416, _, _ = http_request(
                f"{srv.base_url}/2001/11",
                headers=srv.auth_headers({"Range": "bytes=99999999-"}),
            )
            assert st_416 == 416

            # Server remains healthy after 416.
            st_ok, _, body_ok = http_request(
                f"{srv.base_url}/2001/11",
                headers=srv.auth_headers(),
            )
            assert st_ok == 200
            assert sha256_bytes(body_ok) == expected_sha
