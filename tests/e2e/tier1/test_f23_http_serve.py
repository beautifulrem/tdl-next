from __future__ import annotations

import json
import select
import sys
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import MockChannel, MultiDcMockCluster
from helpers_cluster import (
    ServeHandle,
    authenticated_cluster,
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
    with authenticated_cluster(runner) as (cluster, env):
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
    with authenticated_cluster(runner) as (cluster, env):
        seed_file(
            cluster,
            file_id=23001,
            size=65_536,
            seed=270,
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


@pytest.mark.parametrize("mode", ["--json", "--jsonl"])
def test_serve_streams_from_the_printed_url(runner: TdlRunner, mode: str) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        media, _ = seed_file(cluster, file_id=23008, file_name="printed.bin")
        with ServeHandle(
            runner, ["-u", "https://t.me/c/2001/11", mode], env=env
        ) as srv:
            ready = json.loads(srv.stdout_text)
            assert ready["allowlist_count"] == len(ready["items"]) == 1
            item = ready["items"][0]
            assert item["file_name"] == "printed.bin"
            assert item["total_size"] == len(media.data)
            assert item["url"] == f"{srv.base_url}/2001/11"
            status, _, body = http_request(item["url"], headers=srv.auth_headers())
            assert status == 200 and body == media.data


def test_f23_t1_serve_full_file_download_and_accept_ranges(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Authenticated `GET /{peer}/{msg}` returns 200, Accept-Ranges: bytes, and exact SHA-256."""
    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster,
            file_id=23002,
            size=256 * 1024,
            seed=271,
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


@pytest.mark.parametrize(
    ("size", "start", "end"),
    [
        pytest.param(128 * 1024, 0, 4095, id="initial"),
        pytest.param(1_572_864, 500_000, 1_048_575, id="crosses-512KiB"),
        pytest.param(8192, 8191, 8191, id="last-byte"),
    ],
)
def test_f23_t1_serve_single_range(
    runner: TdlRunner, size: int, start: int, end: int
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        media, _ = seed_file(
            cluster,
            file_id=23003,
            size=size,
            seed=272,
            file_name="serve_range.bin",
        )
        with ServeHandle(runner, ["-u", "https://t.me/c/2001/11"], env=env) as srv:
            status, headers, body = http_request(
                f"{srv.base_url}/2001/11",
                headers=srv.auth_headers({"Range": f"bytes={start}-{end}"}),
            )
            assert status == 206
            assert headers.get("content-range") == f"bytes {start}-{end}/{size}"
            assert headers.get("content-length") == str(end - start + 1)
            assert body == media.data[start : end + 1]


def test_f23_t1_serve_with_takeout_clean_sigterm_and_audit_takeout_id(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`dl --serve --takeout` streams via takeout_id and shuts down cleanly on SIGTERM."""
    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster,
            file_id=23005,
            size=128 * 1024,
            seed=274,
            file_name="serve_takeout.bin",
        )
        cluster.clear_audit()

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
        assert "account.initTakeoutSession" in cluster.state.rpc_names
        assert any(
            e.takeout_id is not None for e in cluster.state.rpc_calls("upload.getFile")
        )
        assert "account.finishTakeoutSession" in cluster.state.rpc_names


@pytest.mark.skipif(sys.platform != "linux", reason="needs Linux pipe sizing")
def test_serve_finishes_takeout_when_ready_output_is_blocked(runner: TdlRunner) -> None:
    """A full output pipe must not hold up server shutdown on SIGTERM."""
    import fcntl

    with authenticated_cluster(runner) as (cluster, env):
        args = ["dl", "--serve", "--port", "0", "--takeout", "--json"]
        for msg_id in range(11, 35):
            seed_file(
                cluster,
                file_id=23200 + msg_id,
                msg_id=msg_id,
                size=1024,
                file_name="x" * 200 + ".bin",
            )
            args.extend(["-u", f"https://t.me/c/2001/{msg_id}"])
        cluster.clear_audit()
        proc = runner.spawn(args, env=env)
        assert proc.stdout is not None
        capacity = fcntl.fcntl(proc.stdout, fcntl.F_SETPIPE_SZ, 4096)
        if capacity > 4096:
            pytest.skip("requires a 4 KiB pipe")
        assert select.select([proc.stdout], [], [], 15)[0]
        # Wait for exit before draining stdout, or we would unblock the write.
        proc.terminate()
        assert proc.wait(timeout=10) == 143
        result = runner.collect(proc)
        assert 0 < len(result.stdout) <= capacity
        assert "account.finishTakeoutSession" in cluster.state.rpc_names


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
            size=32_768,
            seed=285,
            chat_id=200,
            msg_id=111,
            file_name="p200.bin",
        )
        _, sha_2001 = seed_file(
            cluster,
            file_id=23107,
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
