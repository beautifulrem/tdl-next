"""Tier 5: Preserve peer-resolution errors in forward/up --to and dl -f."""

from __future__ import annotations

import json
from typing import TYPE_CHECKING

import pytest
from harness.mock_mtproto import FaultRule, MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster, seed_file, sha256_file
from helpers_media import non_part_files

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier5


def test_t5_g11_forward_and_up_to_propagate_peer_resolution_errors(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, ns="g11_ns")
        seed_file(
            cluster,
            file_id=51101,
            dc_id=2,
            size=4096,
            seed=1101,
            msg_id=11,
            file_name="g11_src.bin",
        )

        # 1. AUTH_KEY_DUPLICATED on contacts.resolveUsername -> exit 3 (Auth)
        for target in [
            "@uncached_chan",
            "https://t.me/uncached_chan",
            "987654321",
            "uncached_chan",
        ]:
            rpc_name = (
                "channels.getChannels"
                if target == "987654321"
                else "contacts.resolveUsername"
            )
            cluster.faults.clear()
            cluster.faults.add_rule(
                FaultRule(
                    rpc_name=rpc_name,
                    action="rpc_error",
                    error_code=401,
                    error_message="AUTH_KEY_DUPLICATED",
                    remaining=1,
                )
            )
            res = runner.run(
                [
                    "forward",
                    "--from",
                    "https://t.me/c/2001/11",
                    "--to",
                    target,
                    "--dry-run",
                ],
                env=env,
                timeout=20.0,
            )
            res.assert_exit(3)

        up_file = sandbox.workdir / "g11_up.bin"
        up_file.write_bytes(b"g11-upload-payload")

        cluster.faults.clear()
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="contacts.resolveUsername",
                action="rpc_error",
                error_code=401,
                error_message="AUTH_KEY_DUPLICATED",
                remaining=1,
            )
        )
        res_up_auth = runner.run(
            [
                "up",
                "-p",
                str(up_file),
                "--to",
                "https://t.me/uncached_chan",
            ],
            env=env,
            timeout=20.0,
        )
        res_up_auth.assert_exit(3)

        # 2. USERNAME_NOT_OCCUPIED on contacts.resolveUsername -> exit 6 (NotFound)
        cluster.faults.clear()
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="contacts.resolveUsername",
                action="rpc_error",
                error_code=400,
                error_message="USERNAME_NOT_OCCUPIED",
                remaining=1,
            )
        )
        res_fwd_nf = runner.run(
            [
                "forward",
                "--from",
                "https://t.me/c/2001/11",
                "--to",
                "@uncached_chan",
                "--dry-run",
            ],
            env=env,
            timeout=20.0,
        )
        res_fwd_nf.assert_exit(6)

        cluster.faults.clear()
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="contacts.resolveUsername",
                action="rpc_error",
                error_code=400,
                error_message="USERNAME_NOT_OCCUPIED",
                remaining=1,
            )
        )
        res_up_nf = runner.run(
            [
                "up",
                "-p",
                str(up_file),
                "--to",
                "https://t.me/uncached_chan",
            ],
            env=env,
            timeout=20.0,
        )
        res_up_nf.assert_exit(6)


def test_t5_g12_dl_export_file_propagates_auth_error_and_retries_flood_wait(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        _, expected_sha = seed_file(
            cluster,
            file_id=51201,
            dc_id=2,
            size=16 * 1024,
            seed=1201,
            msg_id=11,
            file_name="g12_exp.bin",
        )

        export_path = sandbox.workdir / "g12_export.json"
        export_path.write_text(
            json.dumps(
                {
                    "id": 2001,
                    "messages": [
                        {
                            "id": 11,
                            "type": "message",
                            "file": "g12_exp.bin",
                        }
                    ],
                }
            ),
            encoding="utf-8",
        )

        # 1. Uncached namespace + 1x AUTH_KEY_DUPLICATED on channels.getChannels -> exit 3 (no NumericId fallback)
        env_auth = bootstrap_authenticated_cluster(runner, cluster, ns="g12_auth")
        cluster.faults.clear()
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="channels.getChannels",
                action="rpc_error",
                error_code=401,
                error_message="AUTH_KEY_DUPLICATED",
                remaining=1,
            )
        )
        dl_auth_dir = sandbox.workdir / "dl_g12_auth"
        dl_auth_dir.mkdir(parents=True, exist_ok=True)
        res_auth = runner.run(
            ["dl", "-f", str(export_path), "-d", str(dl_auth_dir)],
            env=env_auth,
            timeout=20.0,
        )
        res_auth.assert_exit(3)
        assert non_part_files(dl_auth_dir) == []

        # 2. Uncached namespace + 1x FLOOD_WAIT_1 on channels.getChannels -> retries and exits 0
        env_flood = bootstrap_authenticated_cluster(runner, cluster, ns="g12_flood")
        cluster.faults.clear()
        cluster.faults.inject_flood_wait("channels.getChannels", seconds=1, times=1)
        dl_flood_dir = sandbox.workdir / "dl_g12_flood"
        dl_flood_dir.mkdir(parents=True, exist_ok=True)
        runner.run(
            ["dl", "-f", str(export_path), "-d", str(dl_flood_dir)],
            env=env_flood,
            timeout=25.0,
            check=True,
        )
        files = non_part_files(dl_flood_dir)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha
