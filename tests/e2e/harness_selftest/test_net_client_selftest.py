from __future__ import annotations

import base64
import hashlib
import io
import json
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
    MockHttpProxyServer,
    MockNtpServer,
    MockSocks5Server,
    MockUpdateServer,
)

pytestmark = pytest.mark.selftest


def test_stop_still_releases_the_server_when_the_last_snapshot_is_invalid() -> None:
    server = MockNtpServer(host="::1", port=4321)
    with patch("harness.net_client._get_http") as provider:
        post = provider.return_value.post
        post.side_effect = [
            {"id": 7, "port": 4321},
            {"requests_received": 2},
            ValueError("bad response"),
            {},
        ]
        with server:
            assert server.start() is server
            assert server.addr == "[::1]:4321"
            assert len(server.requests_received) == 2
        assert len(server.requests_received) == 2
        assert post.call_args.args[1] == {"action": "stop", "id": 7}
        assert post.call_count == 4


@pytest.mark.parametrize("factory", [MockHttpProxyServer, MockUpdateServer])
def test_tls_setup_failure_stops_the_server_and_removes_temporary_files(
    factory,
) -> None:
    server = factory(use_tls=True)
    started = {
        "id": 3,
        "port": 10003,
        "ca_cert_pem": "fixture",
        "base_url": "https://localhost",
        "public_key_b64": "YWJj",
    }
    with patch("harness.net_client._get_http") as provider:
        post = provider.return_value.post
        post.side_effect = [started, {}, {}]
        with (
            patch.object(Path, "write_text", side_effect=OSError("disk full")),
            pytest.raises(OSError, match="disk full"),
        ):
            server.start()
        assert post.call_args.args[1] == {"action": "stop", "id": 3}
        assert server.cert_path is None
        assert server._tmp_dir is None
        server.stop()
        assert post.call_count == 3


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
