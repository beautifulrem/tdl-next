from __future__ import annotations

import base64
import hashlib
import http.client
import io
import json
import secrets
import socket
import ssl
import struct
import tarfile
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path
from unittest.mock import patch

import pytest
from cryptography import x509
from cryptography.exceptions import InvalidSignature
from cryptography.hazmat.primitives.asymmetric import ed25519

from harness.mock_dc_client import (
    NTP_EPOCH_OFFSET,
    FaultRule,
    MockChannel,
    MockFile,
    MockForumTopic,
    MockHttpProxyServer,
    MockMessage,
    MockNtpServer,
    MockSocks5Server,
    MockUpdateServer,
    MockUser,
    MultiDcMockCluster,
    _decode_bytes,
    _parse_dc_ports,
    resolve_mock_dc_bin,
)

pytestmark = pytest.mark.selftest


def test_mock_dc_client_dto_and_helpers_unit(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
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
    monkeypatch.setenv("TDLN_MOCK_DC_BIN", str(missing_bin))
    with pytest.raises(FileNotFoundError, match="TDLN_MOCK_DC_BIN"):
        resolve_mock_dc_bin()


def test_mock_dc_exits_when_the_runner_pipe_closes(tdl_mock_dc_bin: Path) -> None:
    with MultiDcMockCluster(binary_path=tdl_mock_dc_bin, reuse=False) as cluster:
        proc = cluster._proc
        assert proc is not None and proc.stdin is not None
        assert proc.poll() is None
        # An abrupt runner exit closes the pipe without running atexit or sending SIGTERM.
        proc.stdin.close()
        assert proc.wait(timeout=5) == 0


def test_invalid_history_edits_leave_all_bindings_untouched(
    tdl_mock_dc_bin: Path,
) -> None:
    with MultiDcMockCluster(binary_path=tdl_mock_dc_bin) as cluster:
        state = cluster.state
        original = MockFile(file_id=9001, data=b"old")
        message = state.register_file(original)
        history = state.messages[2001]
        replacement = MockFile(file_id=9001, data=b"new")
        wrong = MockMessage(id=11, peer_channel_id=2002, file=replacement)
        mixed = MockMessage(id=12, peer_user_id=2001)
        both = MockMessage(id=13, peer_channel_id=2001, peer_user_id=2001)
        unbound = MockMessage(id=14)
        with patch.object(state._http, "post") as post:
            with pytest.raises(ValueError, match="peer"):
                state.messages[2001] = [wrong]
            with pytest.raises(ValueError, match="peer"):
                history.append(mixed)
            with pytest.raises(ValueError, match="peer"):
                history[0] = both
            with pytest.raises(ValueError, match="peer"):
                history.extend([unbound, wrong])
            with pytest.raises(ValueError, match="peer"):
                history[1:] = [unbound, mixed]
            with pytest.raises(ValueError, match="peer"):
                history += [unbound, mixed]
            post.assert_not_called()
            assert state.messages[2001] is history and [m.id for m in history] == [
                10,
                11,
            ]
            assert state.messages.peer_field(2001) == "peer_channel_id"
            assert original is state.files[9001] is message.file
            assert unbound.peer_channel_id is None and unbound._state is None
            assert replacement._state is None
            original.data = b"still bound"
            post.assert_called_once()
            post.reset_mock()
            history.clear()
            post.assert_called_once_with(
                "/v1/seed/messages", {"peer_channel_id": 2001, "messages": []}
            )


def test_in_place_history_and_participant_edits_sync_through_local_references(
    tdl_mock_dc_bin: Path,
) -> None:
    with MultiDcMockCluster(binary_path=tdl_mock_dc_bin) as cluster:
        state = cluster.state
        history = state.messages[2001]
        members = state.channels[2001].participants
        members.append(MockUser(id=1002))
        with patch.object(state._http, "post") as post:
            members.reverse()
            members.sort(key=lambda user: user.id)
            history *= 0
            assert post.call_count == 3
            for update, order in zip(
                post.call_args_list[:2], [[1002, 1001], [1001, 1002]], strict=True
            ):
                path, payload = update.args
                assert path == "/v1/seed/participants"
                assert [u["id"] for u in payload["participants"]] == order
            post.assert_called_with(
                "/v1/seed/messages", {"peer_channel_id": 2001, "messages": []}
            )
            assert not state.messages[2001]


def test_bound_channel_and_message_keep_their_peer_keys(tdl_mock_dc_bin: Path) -> None:
    with MultiDcMockCluster(binary_path=tdl_mock_dc_bin) as cluster:
        state = cluster.state
        channel = state.channels[2001]
        message = state.messages[2001][0]
        with patch.object(state._http, "post") as post:
            with pytest.raises(ValueError, match="channel ID"):
                channel.id = 2002
            with pytest.raises(ValueError, match="channel ID"):
                state.channels[2002] = channel
            with pytest.raises(ValueError, match="peer"):
                message.peer_channel_id = 2002
            with pytest.raises(ValueError, match="peer"):
                message.peer_user_id = 2001
            post.assert_not_called()
        assert channel.id == message.peer_channel_id == 2001
        assert message.peer_user_id is None and 2002 not in state.channels
        cluster.reset()
        channel.id = 2002
        message.peer_channel_id = 2002


def test_old_fixtures_stop_writing_after_reset_or_release(
    tdl_mock_dc_bin: Path,
) -> None:
    with MultiDcMockCluster(binary_path=tdl_mock_dc_bin) as cluster:
        state = cluster.state
        first = MockFile(file_id=9001, data=b"first")
        old = state.register_file(first)
        history = state.messages[2001]
        cluster.reset()
        current = MockFile(file_id=9001, data=b"current")
        state.register_file(current)
        with patch.object(state._http, "post") as post:
            old.text = "stale edit"
            first.data = b"stale bytes"
            history.clear()
            post.assert_not_called()
        channel = state.channels[2001]
        history = state.messages[2001]

    # A pooled process can already belong to another test by now.
    with patch.object(state._http, "post") as post:
        current.data = b"late write"
        channel.title = "old channel"
        history.clear()
        post.assert_not_called()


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
            "TDLN_MTPROTO_ENDPOINT": cluster.dc1_endpoint,
            "TDLN_TEST_DC_PUBKEY": cluster.public_key_pem,
            "TDLN_TEST_CDN_PUBKEY": cluster.cdn_public_key_pem,
        }

        # dc_ports parsed into (dc_id, media_only) -> port
        assert (1, False) in cluster.state.dc_ports
        assert (2, False) in cluster.state.dc_ports
        assert (2, True) in cluster.state.dc_ports
        assert (203, False) in cluster.state.dc_ports
        assert all(
            isinstance(p, int) and p > 0 for p in cluster.state.dc_ports.values()
        )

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

    with MultiDcMockCluster() as c1:
        assert c1._proc is not None
        pid1 = c1._proc.pid
        c1.state.expected_phone_code = "99999"
        c1.state.channels[2999] = MockChannel(
            id=2999, access_hash=2999111, title="Ephemeral"
        )
    with MultiDcMockCluster() as c2:
        assert c2._proc is not None
        assert c2._proc.pid == pid1
        assert c2.state.expected_phone_code == "12345"
        assert 2001 in c2.state.channels
        assert 2999 not in c2.state.channels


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
        assert cluster.state._fetch_state()["self_user"]["id"] == custom_self.id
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
        cluster.faults.inject_stall(
            "upload.getFile", stall_seconds=0.5, dc_id=2, times=1
        )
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


def _start_echo_server() -> tuple[socket.socket, int]:
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.bind(("127.0.0.1", 0))
    srv.listen(8)
    port = srv.getsockname()[1]

    def _run() -> None:
        while True:
            try:
                conn, _ = srv.accept()
            except OSError:
                break
            with conn:
                data = conn.recv(1024)
                if data:
                    conn.sendall(b"ECHO:" + data)

    threading.Thread(target=_run, daemon=True).start()
    return srv, port


def test_net_proxy_socks5_http_and_https_tls_pinning() -> None:
    echo_srv, echo_port = _start_echo_server()
    try:
        with MockSocks5Server(auth_credentials=("alice", "s3cr3t")) as socks:
            with socket.create_connection(("127.0.0.1", socks.port), timeout=5) as s:
                s.sendall(b"\x05\x01\x02")
                assert s.recv(2) == b"\x05\x02"
                s.sendall(b"\x01\x05alice\x05wrong")
                assert s.recv(2) == b"\x01\x01"
            with socket.create_connection(("127.0.0.1", socks.port), timeout=5) as s:
                s.sendall(b"\x05\x01\x02")
                assert s.recv(2) == b"\x05\x02"
                s.sendall(b"\x01\x05alice\x06s3cr3t")
                assert s.recv(2) == b"\x01\x00"
                host_b = b"localhost"
                s.sendall(
                    b"\x05\x01\x00\x03"
                    + bytes([len(host_b)])
                    + host_b
                    + struct.pack("!H", echo_port)
                )
                assert s.recv(10)[:2] == b"\x05\x00"
                s.sendall(b"hello")
                assert s.recv(64) == b"ECHO:hello"
            assert ("alice", "wrong", False) in socks.auth_attempts
            assert ("alice", "s3cr3t", True) in socks.auth_attempts
            assert ("localhost", echo_port) in socks.accepted_targets

        with MockHttpProxyServer(auth_credentials=("u1", "p1")) as http_proxy:
            with socket.create_connection(
                ("127.0.0.1", http_proxy.port), timeout=5
            ) as s:
                s.sendall(
                    f"CONNECT 127.0.0.1:{echo_port} HTTP/1.1\r\n"
                    f"Host: 127.0.0.1:{echo_port}\r\n\r\n".encode()
                )
                assert b"407 Proxy Authentication Required" in s.recv(1024)
            tok = base64.b64encode(b"u1:p1").decode("ascii")
            with socket.create_connection(
                ("127.0.0.1", http_proxy.port), timeout=5
            ) as s:
                s.sendall(
                    f"CONNECT 127.0.0.1:{echo_port} HTTP/1.1\r\n"
                    f"Host: 127.0.0.1:{echo_port}\r\n"
                    f"Proxy-Authorization: Basic {tok}\r\n\r\n".encode()
                )
                assert b"200 Connection Established" in s.recv(1024)
                s.sendall(b"http-ok")
                assert s.recv(64) == b"ECHO:http-ok"

        with MockHttpProxyServer(use_tls=True) as https_proxy:
            assert https_proxy.cert_path is not None
            assert https_proxy.proxy_ca_env() == {
                "TDLN_PROXY_CA": str(https_proxy.cert_path)
            }
            cert = x509.load_pem_x509_certificate(
                https_proxy.ca_cert_pem.encode("ascii")
            )
            bc_ext = cert.extensions.get_extension_for_class(x509.BasicConstraints)
            assert bc_ext.critical is True and bc_ext.value.ca is True
            ku_ext = cert.extensions.get_extension_for_class(x509.KeyUsage)
            assert ku_ext.critical is True and ku_ext.value.key_cert_sign is True

            strict_ctx = ssl.create_default_context()
            with (
                pytest.raises(ssl.SSLCertVerificationError),
                socket.create_connection(
                    ("127.0.0.1", https_proxy.port), timeout=5
                ) as raw,
            ):
                strict_ctx.wrap_socket(raw, server_hostname="localhost")

            pinned_ctx = ssl.create_default_context(cafile=str(https_proxy.cert_path))
            with (
                socket.create_connection(
                    ("127.0.0.1", https_proxy.port), timeout=5
                ) as raw,
                pinned_ctx.wrap_socket(raw, server_hostname="localhost") as tls_sock,
            ):
                tls_sock.sendall(
                    f"CONNECT 127.0.0.1:{echo_port} HTTP/1.1\r\n"
                    f"Host: 127.0.0.1:{echo_port}\r\n\r\n".encode()
                )
                assert b"200 Connection Established" in tls_sock.recv(1024)
    finally:
        echo_srv.close()


def test_net_ntp_and_update_ed25519_endpoints() -> None:
    with MockNtpServer(clock_skew_seconds=360.0) as ntp:
        req = bytearray(48)
        req[0] = (4 << 3) | 3
        req[40:48] = b"\x01\x02\x03\x04\x05\x06\x07\x08"
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as udp:
            udp.settimeout(5.0)
            udp.sendto(bytes(req), ("127.0.0.1", ntp.port))
            resp, _ = udp.recvfrom(48)
        assert len(resp) == 48
        assert resp[12:16] == b"LOCL"
        assert resp[24:32] == req[40:48]
        tx_sec, _ = struct.unpack("!II", resp[40:48])
        assert 358.0 <= (tx_sec - NTP_EPOCH_OFFSET - time.time()) <= 362.0
        assert len(ntp.requests_received) == 1

    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    payload = b"#!/bin/sh\necho tdln-v9.9.9\n"
    with MockUpdateServer(tag_name="v9.9.9", payload_bytes=payload) as plain_srv:
        with pytest.raises(urllib.error.HTTPError) as exc_info:
            opener.open(
                f"{plain_srv.base_url}/downloads/tdln_checksums.txt.sig", timeout=5
            )
        assert exc_info.value.code == 404

    with MockUpdateServer(
        tag_name="v9.9.9", payload_bytes=payload, include_signature=True
    ) as sig_srv:
        with opener.open(
            f"{sig_srv.base_url}/repos/beautifulrem/tdl-next/releases/latest", timeout=5
        ) as r_meta:
            meta = json.loads(r_meta.read().decode("utf-8"))
        assets = {a["name"]: a["browser_download_url"] for a in meta["assets"]}
        with opener.open(assets["tdln_MacOS_arm64.tar.gz"], timeout=5) as r_tar:
            tar_bytes = r_tar.read()
        with opener.open(assets["tdln_checksums.txt"], timeout=5) as r_cs:
            cs_bytes = r_cs.read()
        with opener.open(assets["tdln_checksums.txt.sig"], timeout=5) as r_sig:
            sig_bytes = r_sig.read()

        expected_sha = {
            parts[1]: parts[0]
            for line in cs_bytes.decode("utf-8").strip().splitlines()
            for parts in [line.split()]
        }["tdln_MacOS_arm64.tar.gz"]
        assert hashlib.sha256(tar_bytes).hexdigest() == expected_sha
        with tarfile.open(fileobj=io.BytesIO(tar_bytes), mode="r:gz") as tf:
            extracted = tf.extractfile("tdln")
            assert extracted is not None and extracted.read() == payload

        pub = ed25519.Ed25519PublicKey.from_public_bytes(
            sig_srv.signature_public_key_bytes
        )
        pub.verify(sig_bytes, cs_bytes)
        assert (
            "GET",
            "/repos/beautifulrem/tdl-next/releases/latest",
        ) in sig_srv.requests

    with MockUpdateServer(
        tag_name="v9.9.9", include_signature=True, tamper_signature=True
    ) as bad_srv:
        with opener.open(
            f"{bad_srv.base_url}/downloads/tdln_checksums.txt", timeout=5
        ) as r_cs:
            cs_bytes = r_cs.read()
        with opener.open(
            f"{bad_srv.base_url}/downloads/tdln_checksums.txt.sig", timeout=5
        ) as r_sig:
            bad_sig = r_sig.read()
        pub = ed25519.Ed25519PublicKey.from_public_bytes(
            bad_srv.signature_public_key_bytes
        )
        with pytest.raises(InvalidSignature):
            pub.verify(bad_sig, cs_bytes)
