from __future__ import annotations

import hashlib
import http.client
import json
import secrets
import struct
from pathlib import Path

import pytest
from harness.mock_dc_client import (
    FaultRule,
    MockChannel,
    MockFile,
    MockForumTopic,
    MockUser,
    MultiDcMockCluster,
    _decode_bytes,
    _parse_dc_ports,
    resolve_mock_dc_bin,
)

pytestmark = pytest.mark.selftest


def test_mock_dc_client_dto_and_helpers_unit(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    ports = _parse_dc_ports(
        {
            "1": 10001,
            "1_media": 10002,
            "2": 10003,
            "2_media": 10004,
            "4": 10005,
            "4_media": 10006,
            "203": 10203,
        }
    )
    assert ports == {
        (1, False): 10001,
        (1, True): 10002,
        (2, False): 10003,
        (2, True): 10004,
        (4, False): 10005,
        (4, True): 10006,
        (203, False): 10203,
    }

    rule = FaultRule(
        rpc_name="upload.getFile",
        action="stall",
        dc_id=2,
        remaining=2,
        stall_seconds=1.5,
        file_id=99,
    )
    payload = rule.to_payload()
    assert payload == {
        "rpc_name": "upload.getFile",
        "action": "Stall",
        "code": 400,
        "message": "",
        "remaining": 2,
        "stall_ms": 1500,
        "dc_id": 2,
        "file_id": 99,
    }

    raw = secrets.token_bytes(256)
    assert _decode_bytes(raw.hex()) == raw
    assert _decode_bytes({"hex": raw.hex()}) == raw
    assert _decode_bytes(list(raw)) == raw

    missing_bin = tmp_path / "missing-tdl-mock-dc"
    monkeypatch.setenv("TDL_MOCK_DC_BIN", str(missing_bin))
    with pytest.raises(FileNotFoundError):
        resolve_mock_dc_bin()


def test_mock_dc_cluster_lifecycle_health_env_and_reset(tdl_mock_dc_bin: Path) -> None:
    with MultiDcMockCluster(binary_path=tdl_mock_dc_bin) as cluster:
        proc = cluster._proc
        assert proc is not None
        assert proc.poll() is None

        # Startup handshake fields and dc_map_env()
        assert cluster.dc1_endpoint.startswith("127.0.0.1:")
        assert "BEGIN RSA PUBLIC KEY" in cluster.public_key_pem
        assert "BEGIN RSA PUBLIC KEY" in cluster.cdn_public_key_pem

        env = cluster.dc_map_env()
        assert env == {
            "TDL_MTPROTO_ENDPOINT": cluster.dc1_endpoint,
            "TDL_TEST_DC_PUBKEY": cluster.public_key_pem,
            "TDL_TEST_CDN_PUBKEY": cluster.cdn_public_key_pem,
        }

        # dc_ports parsed into (dc_id, media_only) -> port
        assert (1, False) in cluster.state.dc_ports
        assert (2, False) in cluster.state.dc_ports
        assert (2, True) in cluster.state.dc_ports
        assert (203, False) in cluster.state.dc_ports
        assert all(isinstance(p, int) and p > 0 for p in cluster.state.dc_ports.values())

        # /v1/health check
        host_port = cluster.control_url.removeprefix("http://")
        host, port_s = host_port.split(":", 1)
        conn = http.client.HTTPConnection(host, int(port_s), timeout=5.0)
        try:
            conn.request("GET", "/v1/health")
            resp = conn.getresponse()
            assert resp.status == 200
            assert json.loads(resp.read().decode("utf-8"))["ok"] is True
        finally:
            conn.close()

        # Default seed & reset behavior
        assert 2001 in cluster.state.channels
        assert cluster.state.self_user.id == 1001
        assert len(cluster.state.authorized_keys) == 0

        cluster.state.expected_phone_code = "54321"
        cluster.state.require_2fa = True
        cluster.reset()
        assert cluster.state.expected_phone_code == "12345"
        assert cluster.state.require_2fa is False
        assert 2001 in cluster.state.channels
        assert len(cluster.state.authorized_keys) == 0

    assert proc.poll() is not None


def test_mock_dc_cluster_seeding_reactive_mutations_faults_and_inspection(
    tdl_mock_dc_bin: Path,
) -> None:
    with MultiDcMockCluster(binary_path=tdl_mock_dc_bin) as cluster:
        # Reactive self_user & auth_config updates
        custom_self = MockUser(
            id=1009,
            access_hash=999888777,
            first_name="Alt",
            last_name="Self",
            username="altself",
            phone="8613900001009",
            is_self=True,
        )
        cluster.state.self_user = custom_self
        cluster.state.qr_polls_before_success = 2
        cluster.state.qr_migrate_dc = 2

        # Reactive MockChannel mutations (noforwards, participants, topics)
        cluster.state.channels[2001].noforwards = True
        cluster.state.channels[2001].participants.append(
            MockUser(
                id=1002,
                access_hash=222233330001,
                first_name="Alice",
                last_name="Member",
                username="alice",
                phone="15550001002",
                is_self=False,
            )
        )
        forum_ch = MockChannel(
            id=2003,
            access_hash=444455556666,
            title="Forum Channel",
            username="forumchannel",
            megagroup=True,
            broadcast=False,
            forum=True,
            participants=[custom_self],
            topics=[MockForumTopic(id=1, title="General", top_message=10)],
        )
        cluster.state.channels[2003] = forum_ch
        cluster.state.channels[2003].topics.append(
            MockForumTopic(id=2, title="Announcements", top_message=20)
        )

        # File registration & reactive MockMessage attribute mutations
        sample_data = b"hello-mock-dc-payload" * 16
        mf = MockFile(
            file_id=9001,
            dc_id=2,
            data=sample_data,
            file_name="demo.bin",
            mime_type="application/octet-stream",
        )
        msg = cluster.state.register_file(mf, chat_id=2001, msg_id=15)
        msg.date = 1700000999
        msg.text = "Updated demo caption"
        msg.grouped_id = 777
        msg.reply_to_msg_id = 10
        msg.noforwards = True

        # Auth key seeding & inspection
        auth_key = secrets.token_bytes(256)
        expected_kid = struct.unpack("<q", hashlib.sha1(auth_key).digest()[12:20])[0]
        seeded_kid = cluster.seed_auth_key(auth_key)
        assert seeded_kid == expected_kid
        assert expected_kid in cluster.state.authorized_keys
        assert cluster.state.auth_keys[expected_kid] == auth_key

        # Fault injection & clear
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="auth.sendCode",
                action="rpc_error",
                error_code=303,
                error_message="PHONE_MIGRATE_2",
                remaining=1,
            )
        )
        cluster.faults.inject_flood_wait("messages.getHistory", seconds=1, times=1)
        cluster.faults.inject_flood_premium_wait("upload.getFile", seconds=1, times=1)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=0.5, dc_id=2, times=1)
        cluster.faults.inject_tcp_reset("upload.getFile", dc_id=2, times=1)
        cluster.faults.inject_file_reference_expired(times=1)
        cluster.faults.inject_cdn_reupload_needed(times=1)
        cluster.faults.inject_takeout_init_delay(seconds=1, times=1)
        cluster.faults.inject_chat_admin_required(times=1)
        cluster.faults.inject_file_migrate(target_dc=4, times=1)
        cluster.faults.set_partial_cdn_hashes_max_blocks(8)
        assert isinstance(cluster.faults.triggered_history, list)
        cluster.faults.clear()

        # Inspection & clear helpers
        assert isinstance(cluster.state.audit_log, list)
        assert isinstance(cluster.state.rpc_session_ids(), set)
        assert isinstance(cluster.state.media_session_ids(), set)
        assert cluster.state.has_isolated_media_sessions() is False
        assert isinstance(cluster.state.sent_media, list)
        assert isinstance(cluster.state.forwarded_messages, list)
        assert isinstance(cluster.state.uploaded_parts, dict)
        assert isinstance(cluster.state.active_takeouts, set)

        cluster.state.audit_log.clear()
        cluster.state.sent_media.clear()
        cluster.state.forwarded_messages.clear()
        cluster.state.uploaded_parts.clear()
        cluster.clear_audit()
        cluster.clear_sent()
        cluster.clear_uploaded()
