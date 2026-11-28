"""Tier 5: Space-separated negative Telegram peer IDs across up, forward, chat export, and chat users."""

from __future__ import annotations

import json
from typing import TYPE_CHECKING

import pytest
from harness.mock_mtproto import FaultRule, MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster, seed_file

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier5


def test_t5_g13_space_separated_negative_peer_ids(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, ns="g13_ns")
        seed_file(
            cluster,
            file_id=51301,
            dc_id=2,
            size=4096,
            seed=1301,
            msg_id=11,
            file_name="g13_src.bin",
        )

        # 1. `tdl chat export -c -1000000002001 -o <out>` -> exit 0
        export_path = sandbox.workdir / "export_g13.json"
        runner.run(
            ["chat", "export", "-c", "-1000000002001", "-o", str(export_path)],
            env=env,
            timeout=20.0,
            check=True,
        )
        exported = json.loads(export_path.read_text(encoding="utf-8"))
        assert exported["id"] == 2001
        assert len(exported["messages"]) >= 1

        # 2. `tdl chat users -c -1000000002001 -o <out>` -> exit 0
        users_path = sandbox.workdir / "users_g13.json"
        runner.run(
            ["chat", "users", "-c", "-1000000002001", "-o", str(users_path)],
            env=env,
            timeout=20.0,
            check=True,
        )
        users_doc = json.loads(users_path.read_text(encoding="utf-8"))
        assert "users" in users_doc

        # 3. `tdl up -p <file> -c -1000000002001` and `--to -1000000002001` -> exit 0
        up_file_chat = sandbox.workdir / "g13_up_chat.bin"
        up_file_chat.write_bytes(b"g13-upload-chat-payload")
        res_up_chat = runner.run(
            ["--json", "up", "-p", str(up_file_chat), "-c", "-1000000002001"],
            env=env,
            timeout=20.0,
            check=True,
        )
        up_chat_doc = res_up_chat.json()
        assert up_chat_doc["uploaded"][0]["target_peer_id"] == 2001

        up_file_to = sandbox.workdir / "g13_up_to.bin"
        up_file_to.write_bytes(b"g13-upload-to-payload")
        res_up_to = runner.run(
            ["--json", "up", "-p", str(up_file_to), "--to", "-1000000002001"],
            env=env,
            timeout=20.0,
            check=True,
        )
        up_to_doc = res_up_to.json()
        assert up_to_doc["uploaded"][0]["target_peer_id"] == 2001

        # 4. `tdl forward --from https://t.me/c/2001/11 --to -1000000002001 --dry-run` -> exit 0
        res_fwd_ok = runner.run(
            [
                "--json",
                "forward",
                "--from",
                "https://t.me/c/2001/11",
                "--to",
                "-1000000002001",
                "--dry-run",
            ],
            env=env,
            timeout=20.0,
            check=True,
        )
        fwd_doc = res_fwd_ok.json()
        assert fwd_doc["dry_run_items"][0]["to_peer_id"] == 2001

        # 5. Uncached negative channel ID `--to -1000987654321` under AUTH_KEY_DUPLICATED -> exit 3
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
        res_fwd_auth = runner.run(
            [
                "forward",
                "--from",
                "https://t.me/c/2001/11",
                "--to",
                "-1000987654321",
                "--dry-run",
            ],
            env=env,
            timeout=20.0,
        )
        res_fwd_auth.assert_exit(3)
