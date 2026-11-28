"""Tier 3 Pair 6: Forward (`direct` -> `clone` fallback) + `--edit` Expr + `--silent` + `--desc`."""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest
from harness.fixtures import write_chat_export_json
from harness.mock_mtproto import MockChannel, MultiDcMockCluster
from helpers_cluster import (
    bootstrap_authenticated_cluster,
    reassemble_uploaded_parts,
    seed_file,
    sha256_bytes,
)

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier3


@pytest.mark.feature("F12", "F21")
def test_t3_forward_noforwards_clone_fallback_and_edit_silent_desc(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """`forward --mode direct --silent --desc` falls back to clone on `noforwards=True` and applies `--edit`."""
    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2002] = MockChannel(
            id=2002,
            access_hash=333344445555,
            title="Protected Source",
            username="protectedsrc",
            noforwards=True,
        )
        cluster.state.channels[2003] = MockChannel(
            id=2003,
            access_hash=444455556666,
            title="Target Channel",
            username="targetchan",
        )
        env = bootstrap_authenticated_cluster(runner, cluster)

        _, sha21 = seed_file(
            cluster,
            file_id=30601,
            dc_id=2,
            size=32_768,
            seed=340,
            chat_id=2002,
            msg_id=21,
            file_name="p21.bin",
            noforwards=True,
            text="first post",
        )
        _, sha22 = seed_file(
            cluster,
            file_id=30602,
            dc_id=2,
            size=32_768,
            seed=341,
            chat_id=2002,
            msg_id=22,
            file_name="p22.bin",
            noforwards=True,
            text="second post",
        )
        _, sha23 = seed_file(
            cluster,
            file_id=30603,
            dc_id=2,
            size=32_768,
            seed=342,
            chat_id=2002,
            msg_id=23,
            file_name="p23.bin",
            noforwards=True,
            text="third post",
        )

        # 1. Protected source auto-rejects forwardMessages -> falls back to clone in --desc order.
        runner.run(
            [
                "forward",
                "--from",
                "https://t.me/c/2002/21",
                "--from",
                "https://t.me/c/2002/22",
                "--from",
                "https://t.me/c/2002/23",
                "--to",
                "targetchan",
                "--mode",
                "direct",
                "--silent",
                "--desc",
            ],
            env=env,
            timeout=25.0,
            check=True,
        )

        assert not cluster.state.forwarded_messages
        assert len(cluster.state.sent_media) == 3
        assert all(m["peer_id"] == 2003 for m in cluster.state.sent_media)
        assert all(m["silent"] is True for m in cluster.state.sent_media)
        sent_captions = [m["caption"] for m in cluster.state.sent_media]
        assert sent_captions == ["third post", "second post", "first post"]

        uploaded_shas = {
            sha256_bytes(reassemble_uploaded_parts(cluster, fid))
            for fid in cluster.state.uploaded_parts
        }
        assert uploaded_shas == {sha21, sha22, sha23}

        # 2. --edit forces clone with transformed HTML caption and --silent.
        cluster.state.sent_media.clear()
        cluster.state.uploaded_parts.clear()
        runner.run(
            [
                "forward",
                "--from",
                "https://t.me/c/2002/21",
                "--to",
                "targetchan",
                "--mode",
                "direct",
                "--edit",
                'Message.Message + " <i>copy</i>"',
                "--silent",
                "--desc",
            ],
            env=env,
            timeout=20.0,
            check=True,
        )
        assert not cluster.state.forwarded_messages
        assert len(cluster.state.sent_media) == 1
        assert cluster.state.sent_media[0]["silent"] is True
        assert cluster.state.sent_media[0]["caption"] == "first post copy"
        assert {
            "kind": "italic",
            "offset": 11,
            "length": 4,
        } in cluster.state.sent_media[0]["entities"]
        fid = next(iter(cluster.state.uploaded_parts))
        assert sha256_bytes(reassemble_uploaded_parts(cluster, fid)) == sha21


@pytest.mark.feature("F12", "F14", "F21")
def test_t3_forward_to_router_thread_and_dry_run_no_rpc_mutation(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """`forward --from export.json --to <router> --edit ... --silent --dry-run` performs zero mutations."""
    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2002] = MockChannel(
            id=2002,
            access_hash=333344445555,
            title="Forum Target",
            username="targetchan",
            forum=True,
        )
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster,
            file_id=30604,
            dc_id=2,
            size=16_384,
            seed=343,
            chat_id=2001,
            msg_id=11,
            file_name="dry11.bin",
            text="skip route",
        )
        seed_file(
            cluster,
            file_id=30605,
            dc_id=2,
            size=16_384,
            seed=344,
            chat_id=2001,
            msg_id=12,
            file_name="dry12.bin",
            text="thread route",
        )
        export_json = write_chat_export_json(
            sandbox.workdir / "fwd_dry.json",
            chat_id=2001,
            messages=[
                {"id": 11, "type": "message", "file": "dry11.bin"},
                {"id": 12, "type": "message", "file": "dry12.bin"},
            ],
        )
        cluster.state.audit_log.clear()

        res = runner.run(
            [
                "forward",
                "--from",
                str(export_json),
                "--to",
                'Message.ID > 11 ? { Peer: "targetchan", Thread: 5 } : ""',
                "--edit",
                'Message.Message + " [dry]"',
                "--silent",
                "--dry-run",
            ],
            env=env,
            check=True,
        )

        assert not cluster.state.forwarded_messages
        assert not cluster.state.sent_media
        assert not cluster.state.uploaded_parts
        rpcs = {e.rpc_name for e in cluster.state.audit_log}
        assert "messages.forwardMessages" not in rpcs
        assert "messages.sendMedia" not in rpcs
        assert "messages.sendMultiMedia" not in rpcs
        combined = res.stdout + res.stderr
        assert "targetchan" in combined or "12" in combined
