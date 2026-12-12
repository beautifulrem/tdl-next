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

pytestmark = pytest.mark.tier1


def test_serve_holds_the_account_until_shutdown(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        media, _ = seed_file(cluster, file_id=23000, msg_id=11)
        backup = sandbox.workdir / "serve.backup.tdln"
        runner.run(["backup", "-d", str(backup)], env=env, check=True)
        with ServeHandle(runner, ["-u", "https://t.me/c/2001/11"], env=env) as srv:
            for args in [["recover", "-f", str(backup)], ["logout"]]:
                result = runner.run(args, env=env)
                result.assert_exit(2)
                assert "transfer" in result.stderr
            status, _, body = http_request(
                f"{srv.base_url}/2001/11", headers=srv.auth_headers()
            )
            assert status == 200 and body == media.data
        runner.run(["recover", "-f", str(backup)], env=env, check=True)
        runner.run(["logout"], env=env, check=True)


def test_f23_t1_serve_binds_localhost_and_authenticates_root(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`dl --serve` binds 127.0.0.1 and serves root index with bearer authentication."""
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster,
            file_id=23001,
            dc_id=2,
            size=65_536,
            seed=270,
            chat_id=2001,
            msg_id=11,
            file_name="serve_root.bin",
        )

        with ServeHandle(runner, ["-u", "https://t.me/c/2001/11"], env=env) as srv:
            assert srv.base_url.startswith("http://127.0.0.1:")
            assert "0.0.0.0" not in srv.base_url
            assert srv.token is not None and len(srv.token) >= 8

            status, _headers, body = http_request(
                f"{srv.base_url}/",
                headers=srv.auth_headers(),
            )
            assert status == 200
            text = body.decode("utf-8", errors="replace")
            assert "2001/11" in text or "serve_root.bin" in text


def test_f23_t1_serve_full_file_download_and_accept_ranges(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Authenticated `GET /{peer}/{msg}` returns 200, Accept-Ranges: bytes, and exact SHA-256."""
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=23002,
            dc_id=2,
            size=256 * 1024,
            seed=271,
            chat_id=2001,
            msg_id=11,
            file_name="serve_full.bin",
        )

        with ServeHandle(runner, ["-u", "https://t.me/c/2001/11"], env=env) as srv:
            status, headers, body = http_request(
                f"{srv.base_url}/2001/11",
                headers=srv.auth_headers(),
            )
            assert status == 200
            assert headers.get("accept-ranges", "").lower() == "bytes"
            assert sha256_bytes(body) == expected_sha


def test_f23_t1_serve_single_byte_range_206_partial_content(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`Range: bytes=0-4095` returns 206 Partial Content with accurate Content-Range and slice."""
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        mock_file, _ = seed_file(
            cluster,
            file_id=23003,
            dc_id=2,
            size=128 * 1024,
            seed=272,
            chat_id=2001,
            msg_id=11,
            file_name="serve_range.bin",
        )

        with ServeHandle(runner, ["-u", "https://t.me/c/2001/11"], env=env) as srv:
            status, headers, body = http_request(
                f"{srv.base_url}/2001/11",
                headers=srv.auth_headers({"Range": "bytes=0-4095"}),
            )
            assert status == 206
            assert headers.get("content-range") == f"bytes 0-4095/{len(mock_file.data)}"
            assert headers.get("content-length") == "4096"
            assert body == mock_file.data[:4096]


def test_f23_t1_serve_multi_chunk_range_across_512kib_boundary(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Multi-chunk `Range` spanning across 512 KiB boundary returns exact byte slice."""
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        mock_file, _ = seed_file(
            cluster,
            file_id=23004,
            dc_id=2,
            size=1_572_864,
            seed=273,
            chat_id=2001,
            msg_id=11,
            file_name="serve_multichunk.bin",
        )

        with ServeHandle(runner, ["-u", "https://t.me/c/2001/11"], env=env) as srv:
            status, headers, body = http_request(
                f"{srv.base_url}/2001/11",
                headers=srv.auth_headers({"Range": "bytes=500000-1048575"}),
            )
            assert status == 206
            assert headers.get("content-range") == "bytes 500000-1048575/1572864"
            assert len(body) == 548_576
            assert body == mock_file.data[500_000:1_048_576]


def test_f23_t1_serve_with_takeout_clean_sigterm_and_audit_takeout_id(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`dl --serve --takeout` streams via takeout_id and shuts down cleanly on SIGTERM."""
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=23005,
            dc_id=2,
            size=128 * 1024,
            seed=274,
            chat_id=2001,
            msg_id=11,
            file_name="serve_takeout.bin",
        )
        cluster.state.audit_log.clear()

        with ServeHandle(
            runner, ["-u", "https://t.me/c/2001/11", "--takeout"], env=env
        ) as srv:
            status, _headers, body = http_request(
                f"{srv.base_url}/2001/11",
                headers=srv.auth_headers(),
            )
            assert status == 200
            assert sha256_bytes(body) == expected_sha

        assert srv.result is not None
        assert srv.result.returncode == 143
        assert any(
            e.rpc_name == "account.initTakeoutSession" for e in cluster.state.audit_log
        )
        assert any(
            e.rpc_name == "upload.getFile" and e.takeout_id is not None
            for e in cluster.state.audit_log
        )
        assert any(
            e.rpc_name == "account.finishTakeoutSession"
            for e in cluster.state.audit_log
        )


def test_f23_t1_cache_key_peer_msg_no_collision(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Cache keys by (peer_id, msg_id) rather than naive concatenation (200+111 vs 2001+11)."""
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
