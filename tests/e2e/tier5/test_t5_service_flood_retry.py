"""Tier 5: Transient FLOOD_WAIT on dl/chat metadata RPCs retries cleanly and exits 0."""

from __future__ import annotations

import json
from typing import TYPE_CHECKING

import pytest
from harness.mock_mtproto import FaultRule, MultiDcMockCluster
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

pytestmark = pytest.mark.tier5


def test_t5_dl_and_chat_services_retry_transient_flood_wait(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=50601,
            dc_id=2,
            size=32 * 1024,
            seed=601,
            msg_id=11,
            file_name="g06_retry.bin",
        )

        # 1. channels.getMessages during `tdl dl`
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="channels.getMessages",
                action="rpc_error",
                error_code=420,
                error_message="FLOOD_WAIT_1",
                remaining=1,
            )
        )
        dl_dir = sandbox.workdir / "dl_g06"
        dl_dir.mkdir(parents=True, exist_ok=True)
        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(dl_dir)],
            env=env,
            timeout=20.0,
            check=True,
        )
        dl_files = non_part_files(dl_dir)
        assert len(dl_files) == 1
        assert sha256_file(dl_files[0]) == expected_sha

        # 2. messages.getHistory during `tdl chat export`
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="messages.getHistory",
                action="rpc_error",
                error_code=420,
                error_message="FLOOD_WAIT_1",
                remaining=1,
            )
        )
        export_path = sandbox.workdir / "export_g06.json"
        runner.run(
            ["chat", "export", "-c", "testchannel", "-o", str(export_path)],
            env=env,
            timeout=20.0,
            check=True,
        )
        exported = json.loads(export_path.read_text(encoding="utf-8"))
        assert len(exported["messages"]) >= 1

        # 3. channels.getParticipants during `tdl chat users`
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="channels.getParticipants",
                action="rpc_error",
                error_code=420,
                error_message="FLOOD_WAIT_1",
                remaining=1,
            )
        )
        users_path = sandbox.workdir / "users_g06.json"
        runner.run(
            ["chat", "users", "-c", "testchannel", "-o", str(users_path)],
            env=env,
            timeout=20.0,
            check=True,
        )
        users_doc = json.loads(users_path.read_text(encoding="utf-8"))
        assert "users" in users_doc

        # 4. messages.getDialogs during `tdl chat ls`
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="messages.getDialogs",
                action="rpc_error",
                error_code=420,
                error_message="FLOOD_WAIT_1",
                remaining=1,
            )
        )
        ls_res = runner.run(
            ["chat", "ls", "-o", "json"],
            env=env,
            timeout=20.0,
            check=True,
        )
        dialogs = ls_res.json()
        assert any(d["id"] == 2001 for d in dialogs)


def test_t5_g07_file_ref_refresh_and_foreign_auth_flood_wait_in_dl_and_serve(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    # 1. FILE_REFERENCE_EXPIRED + FLOOD_WAIT_1 on channels.getMessages refresh in `tdl dl`
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, ns="g07_fr_dl")
        _, expected_sha = seed_file(
            cluster,
            file_id=50701,
            dc_id=2,
            size=64 * 1024,
            seed=701,
            msg_id=11,
            file_name="g07_fr_dl.bin",
        )
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="upload.getFile",
                action="rpc_error",
                error_code=400,
                error_message="FILE_REFERENCE_EXPIRED",
                remaining=1,
                on_trigger=lambda _st, _ctx: cluster.faults.inject_flood_wait(
                    "channels.getMessages", seconds=1, times=1
                ),
            )
        )
        dl_dir = sandbox.workdir / "dl_g07_fr"
        dl_dir.mkdir(parents=True, exist_ok=True)
        res = runner.run(
            ["--jsonl", "dl", "-u", "https://t.me/c/2001/11", "-d", str(dl_dir)],
            env=env,
            timeout=25.0,
            check=True,
        )
        dl_files = non_part_files(dl_dir)
        assert len(dl_files) == 1
        assert sha256_file(dl_files[0]) == expected_sha
        assert "rate-limit FloodWait on DC 1" in res.stderr

    # 2. FILE_REFERENCE_EXPIRED + FLOOD_WAIT_1 on channels.getMessages refresh in `tdl dl --serve`
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, ns="g07_fr_serve")
        _, expected_sha = seed_file(
            cluster,
            file_id=50702,
            dc_id=2,
            size=64 * 1024,
            seed=702,
            msg_id=11,
            file_name="g07_fr_serve.bin",
        )
        with ServeHandle(runner, ["-u", "https://t.me/c/2001/11"], env=env) as srv:
            cluster.faults.inject_file_reference_expired(times=1)
            cluster.faults.inject_flood_wait("channels.getMessages", seconds=1, times=1)
            status, _headers, body = http_request(
                f"{srv.base_url}/2001/11",
                headers=srv.auth_headers(),
                timeout=20.0,
            )
            assert status == 200
            assert sha256_bytes(body) == expected_sha

    # 3. FLOOD_WAIT_1 on auth.exportAuthorization (home DC 1) and auth.importAuthorization (foreign DC 2) in `tdl dl`
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, ns="g07_auth_dl")
        _, expected_sha = seed_file(
            cluster,
            file_id=50703,
            dc_id=2,
            size=32 * 1024,
            seed=703,
            msg_id=11,
            file_name="g07_auth_dl.bin",
        )
        cluster.faults.inject_flood_wait("auth.exportAuthorization", seconds=1, times=1)
        cluster.faults.inject_flood_wait("auth.importAuthorization", seconds=1, times=1)
        dl_dir = sandbox.workdir / "dl_g07_auth"
        dl_dir.mkdir(parents=True, exist_ok=True)
        res = runner.run(
            ["--jsonl", "dl", "-u", "https://t.me/c/2001/11", "-d", str(dl_dir)],
            env=env,
            timeout=25.0,
            check=True,
        )
        dl_files = non_part_files(dl_dir)
        assert len(dl_files) == 1
        assert sha256_file(dl_files[0]) == expected_sha
        assert "rate-limit FloodWait on DC 1" in res.stderr
        assert "rate-limit FloodWait on DC 2" in res.stderr

    # 4. FLOOD_WAIT_1 on auth.exportAuthorization and auth.importAuthorization in `tdl dl --serve`
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, ns="g07_auth_serve")
        _, expected_sha = seed_file(
            cluster,
            file_id=50704,
            dc_id=2,
            size=32 * 1024,
            seed=704,
            msg_id=11,
            file_name="g07_auth_serve.bin",
        )
        cluster.faults.inject_flood_wait("auth.exportAuthorization", seconds=1, times=1)
        cluster.faults.inject_flood_wait("auth.importAuthorization", seconds=1, times=1)
        with ServeHandle(runner, ["-u", "https://t.me/c/2001/11"], env=env) as srv:
            status, _headers, body = http_request(
                f"{srv.base_url}/2001/11",
                headers=srv.auth_headers(),
                timeout=20.0,
            )
            assert status == 200
            assert sha256_bytes(body) == expected_sha


def test_t5_g08_numeric_peer_resolve_and_noforwards_forward_retry_flood_wait(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster,
            file_id=50801,
            dc_id=2,
            size=16 * 1024,
            seed=801,
            msg_id=11,
            file_name="g08_restr.bin",
        )

        # 1. `tdl chat export -c 2001` with FLOOD_WAIT_1 on channels.getChannels + messages.getDialogs
        cluster.faults.inject_flood_wait("channels.getChannels", seconds=1, times=1)
        cluster.faults.inject_flood_wait("messages.getDialogs", seconds=1, times=1)
        export_path = sandbox.workdir / "export_g08.json"
        runner.run(
            ["chat", "export", "-c", "2001", "-o", str(export_path)],
            env=env,
            timeout=25.0,
            check=True,
        )
        exported = json.loads(export_path.read_text(encoding="utf-8"))
        assert len(exported["messages"]) >= 1

        # 2. `tdl --json forward --dry-run` on noforwards=True channel with FLOOD_WAIT_1 on messages.getDialogs
        cluster.state.channels[2001].noforwards = True
        cluster.faults.inject_flood_wait("messages.getDialogs", seconds=1, times=1)
        fwd_res = runner.run(
            [
                "--json",
                "forward",
                "--from",
                "https://t.me/testchannel/11",
                "--to",
                "testchannel",
                "--dry-run",
            ],
            env=env,
            timeout=25.0,
            check=True,
        )
        fwd_doc = fwd_res.json()
        assert fwd_doc["dry_run_items"][0]["mode"] == "clone"
