"""Tier 4 Scenario 06: Protected channel mirroring with export, forward fallback to clone, --edit, --silent."""

from __future__ import annotations

import json
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import MockChannel, MultiDcMockCluster
from helpers_cluster import (
    bootstrap_authenticated_cluster,
    reassemble_uploaded_parts,
    seed_file,
    sha256_bytes,
)

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier4


def test_t4_s06_channel_mirror_export_direct_fallback_clone_edit_silent(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """E2E S06: noforwards=True source -> chat export -> forward --mode direct fallback to clone + --edit + --silent."""
    mirror_json = sandbox.workdir / "mirror_export.json"

    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2001].noforwards = True
        cluster.state.channels[2002] = MockChannel(
            id=2002,
            access_hash=333344445555,
            title="Mirror Target",
            username="targetchan",
        )
        env = bootstrap_authenticated_cluster(runner, cluster)

        _, sha_a = seed_file(
            cluster,
            file_id=40601,
            dc_id=2,
            size=65_536,
            seed=601,
            msg_id=11,
            file_name="mirror_a.bin",
            noforwards=True,
            text="post A",
        )
        _, sha_b = seed_file(
            cluster,
            file_id=40602,
            dc_id=2,
            size=65_536,
            seed=602,
            msg_id=12,
            file_name="mirror_b.bin",
            noforwards=True,
            text="post B",
        )

        # Export only media messages (without --all, skips text-only msg 10).
        runner.run(
            [
                "chat",
                "export",
                "-c",
                "testchannel",
                "-T",
                "id",
                "-i",
                "10,20",
                "-o",
                str(mirror_json),
            ],
            env=env,
            check=True,
        )
        exported = json.loads(mirror_json.read_text(encoding="utf-8"))
        assert {m["id"] for m in exported["messages"]} == {11, 12}

        # 1. Direct forward against noforwards=True source automatically falls back to clone.
        cluster.state.audit_log.clear()
        runner.run(
            [
                "forward",
                "--from",
                str(mirror_json),
                "--to",
                "targetchan",
                "--mode",
                "direct",
                "--silent",
            ],
            env=env,
            check=True,
        )
        assert not cluster.state.forwarded_messages
        assert len(cluster.state.sent_media) == 2
        assert all(m.get("silent") is True for m in cluster.state.sent_media)
        assert {
            sha256_bytes(reassemble_uploaded_parts(cluster, fid))
            for fid in cluster.state.uploaded_parts
        } == {sha_a, sha_b}

        # 2. --mode direct with literal --edit HTML clones with edited caption and --silent.
        cluster.state.sent_media.clear()
        cluster.state.uploaded_parts.clear()
        cluster.state.forwarded_messages.clear()

        runner.run(
            [
                "forward",
                "--from",
                str(mirror_json),
                "--to",
                "targetchan",
                "--mode",
                "direct",
                "--edit",
                "<b>[mirrored]</b>",
                "--silent",
            ],
            env=env,
            check=True,
        )
        assert not cluster.state.forwarded_messages
        assert len(cluster.state.sent_media) == 2
        assert all(m.get("silent") is True for m in cluster.state.sent_media)
        for m in cluster.state.sent_media:
            assert m.get("caption") == "[mirrored]"
            assert {"kind": "bold", "offset": 0, "length": len("[mirrored]")} in m.get(
                "entities", []
            )
        assert {
            sha256_bytes(reassemble_uploaded_parts(cluster, fid))
            for fid in cluster.state.uploaded_parts
        } == {sha_a, sha_b}
