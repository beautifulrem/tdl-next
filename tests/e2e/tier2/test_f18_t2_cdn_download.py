from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import FaultRule, MultiDcMockCluster
from helpers_cluster import (
    ServeHandle,
    bootstrap_authenticated_cluster,
    http_request,
    seed_file,
    sha256_bytes,
    sha256_file,
)
from helpers_media import non_part_files

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


@pytest.mark.parametrize(
    ("takeout", "serve"), [(False, False), (True, False), (True, True)]
)
def test_f18_t2_corrupted_file_hash_triggers_master_dc_fallback(
    runner: TdlRunner, sandbox: Sandbox, takeout: bool, serve: bool
) -> None:
    """Corrupted CDN FileHash digests are rejected and fall back to master DC upload.getFile."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=18101,
            dc_id=2,
            size=512 * 1024,
            seed=130,
            file_name="cdn_corrupt.bin",
            cdn_enabled=True,
            cdn_corrupt_hash=True,
        )
        cluster.state.audit_log.clear()

        args = ["-u", "https://t.me/c/2001/11"]
        if takeout:
            args.append("--takeout")
        if serve:
            with ServeHandle(runner, args, env=env) as srv:
                status, _, body = http_request(
                    f"{srv.base_url}/2001/11", headers=srv.auth_headers()
                )
                assert status == 200
                assert sha256_bytes(body) == expected_sha
        else:
            runner.run(["dl", *args, "-d", str(out_dir)], env=env, check=True)
            files = non_part_files(out_dir, recursive=False)
            assert len(files) == 1
            assert sha256_file(files[0]) == expected_sha

        rpc_names = [e.rpc_name for e in cluster.state.audit_log]
        assert "upload.getCdnFile" in rpc_names
        first_cdn_idx = rpc_names.index("upload.getCdnFile")
        assert any(
            e.rpc_name == "upload.getFile" and e.dc_id == 2
            for e in cluster.state.audit_log[first_cdn_idx + 1 :]
        ), "Expected fallback upload.getFile on master DC2 after CDN FileHash mismatch"
        ids = {
            e.takeout_id
            for e in cluster.state.audit_log
            if e.rpc_name == "upload.getFile"
        }
        assert len(ids) == 1
        assert (None not in ids) == takeout


def test_f18_t2_repeated_cdn_reupload_needed_recovers(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Repeated upload.cdnFileReuploadNeeded responses recover cleanly with valid SHA-256."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=18102,
            dc_id=2,
            size=256 * 1024,
            seed=131,
            file_name="cdn_reup2.bin",
            cdn_enabled=True,
        )
        cluster.faults.inject_cdn_reupload_needed(times=2)
        cluster.state.audit_log.clear()

        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir)],
            env=env,
            check=True,
        )

        files = non_part_files(out_dir, recursive=False)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha
        history = cluster.faults.triggered_history
        assert (
            sum("upload.getCdnFile@203:cdn_reupload_needed:" in h for h in history) >= 2
        ), f"Expected >=2 cdn_reupload_needed triggers, got {history}"
        assert (
            sum(e.rpc_name == "upload.reuploadCdnFile" for e in cluster.state.audit_log)
            >= 2
        ), "Expected >=2 upload.reuploadCdnFile calls on master DC"
        cdn_calls = [
            e
            for e in cluster.state.audit_log
            if e.rpc_name == "upload.getCdnFile" and e.dc_id == 203
        ]
        assert len(cdn_calls) >= 3, (
            f"Expected >=3 upload.getCdnFile calls on DC203 (2 faulted + recovery), got {len(cdn_calls)}"
        )
        first_cdn_idx = next(
            i
            for i, e in enumerate(cluster.state.audit_log)
            if e.rpc_name == "upload.getCdnFile"
        )
        assert not any(
            e.rpc_name == "upload.getFile" and e.dc_id == 2
            for e in cluster.state.audit_log[first_cdn_idx + 1 :]
        ), "Expected CDN reupload recovery on DC203 without falling back to master DC2"


def test_f18_t2_file_token_invalid_falls_back_to_master_dc(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """FILE_TOKEN_INVALID on upload.getCdnFile triggers master-DC fallback and succeeds."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=18103,
            dc_id=2,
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
        cluster.state.audit_log.clear()

        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir)],
            env=env,
            check=True,
        )

        files = non_part_files(out_dir, recursive=False)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha
        history = cluster.faults.triggered_history
        assert any(
            "upload.getCdnFile@203:rpc_error:FILE_TOKEN_INVALID" in h for h in history
        ), f"Expected FILE_TOKEN_INVALID on CDN DC203, got {history}"
        rpc_names = [e.rpc_name for e in cluster.state.audit_log]
        assert "upload.getCdnFile" in rpc_names
        first_cdn_idx = rpc_names.index("upload.getCdnFile")
        assert any(
            e.rpc_name == "upload.getFile" and e.dc_id == 2
            for e in cluster.state.audit_log[first_cdn_idx + 1 :]
        ), "Expected fallback upload.getFile on master DC2 after FILE_TOKEN_INVALID"


def test_f18_t2_cdn_tcp_reset_and_flood_wait_recover(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """CDN DC203 recovers from transient TCP reset and FLOOD_WAIT_1 without corruption."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=18104,
            dc_id=2,
            size=512 * 1024,
            seed=133,
            file_name="cdn_net.bin",
            cdn_enabled=True,
        )
        cluster.faults.inject_tcp_reset("upload.getCdnFile", dc_id=203, times=1)
        cluster.faults.inject_flood_wait("upload.getCdnFile", seconds=1, times=1)
        cluster.state.audit_log.clear()

        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir)],
            env=env,
            timeout=20.0,
            check=True,
        )

        files = non_part_files(out_dir, recursive=False)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha
        history = cluster.faults.triggered_history
        assert any("upload.getCdnFile@203:tcp_reset:" in h for h in history), (
            f"Expected tcp_reset on CDN DC203, got {history}"
        )
        assert any(
            "upload.getCdnFile@203:rpc_error:FLOOD_WAIT_1" in h for h in history
        ), f"Expected FLOOD_WAIT_1 on CDN DC203, got {history}"
        cdn_calls = [
            e
            for e in cluster.state.audit_log
            if e.rpc_name == "upload.getCdnFile" and e.dc_id == 203
        ]
        assert len(cdn_calls) >= 3, (
            f"Expected >=3 upload.getCdnFile calls on DC203 (2 faulted + recovery), got {len(cdn_calls)}"
        )
        first_cdn_idx = next(
            i
            for i, e in enumerate(cluster.state.audit_log)
            if e.rpc_name == "upload.getCdnFile"
        )
        assert not any(
            e.rpc_name == "upload.getFile" and e.dc_id == 2
            for e in cluster.state.audit_log[first_cdn_idx + 1 :]
        ), "Expected transient CDN recovery on DC203 without falling back to master DC2"
