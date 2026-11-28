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
import warnings

import pytest
from cryptography import x509
from cryptography.exceptions import InvalidSignature
from cryptography.hazmat.primitives.asymmetric import ed25519
from harness.mock_net import (
    NTP_EPOCH_OFFSET,
    MockHttpProxyServer,
    MockNtpServer,
    MockSocks5Server,
    MockUpdateServer,
)

pytestmark = pytest.mark.selftest


def _start_echo_server() -> tuple[socket.socket, int, threading.Thread]:
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.bind(("127.0.0.1", 0))
    srv.listen(4)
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

    t = threading.Thread(target=_run, daemon=True)
    t.start()
    return srv, port, t


def test_socks5_no_auth_and_user_pass_auth() -> None:
    echo_srv, echo_port, _t = _start_echo_server()
    try:
        # 1. No-auth SOCKS5
        with MockSocks5Server() as proxy:
            with socket.create_connection(("127.0.0.1", proxy.port), timeout=5) as s:
                s.sendall(b"\x05\x01\x00")
                assert s.recv(2) == b"\x05\x00"
                req = b"\x05\x01\x00\x01" + socket.inet_aton("127.0.0.1") + struct.pack("!H", echo_port)
                s.sendall(req)
                rep = s.recv(10)
                assert rep[:2] == b"\x05\x00"
                s.sendall(b"ping")
                assert s.recv(64) == b"ECHO:ping"
            assert ("127.0.0.1", echo_port) in proxy.accepted_targets

        # 2. Username/password SOCKS5 (valid + invalid)
        with MockSocks5Server(auth_credentials=("alice", "s3cr3t")) as proxy:
            # Invalid password must return 01 01 and close
            with socket.create_connection(("127.0.0.1", proxy.port), timeout=5) as s:
                s.sendall(b"\x05\x01\x02")
                assert s.recv(2) == b"\x05\x02"
                s.sendall(b"\x01\x05alice\x05wrong")
                assert s.recv(2) == b"\x01\x01"
                assert s.recv(1) == b""

            # Valid password succeeds via domain ATYP=0x03
            with socket.create_connection(("127.0.0.1", proxy.port), timeout=5) as s:
                s.sendall(b"\x05\x01\x02")
                assert s.recv(2) == b"\x05\x02"
                s.sendall(b"\x01\x05alice\x06s3cr3t")
                assert s.recv(2) == b"\x01\x00"
                host_b = b"localhost"
                s.sendall(b"\x05\x01\x00\x03" + bytes([len(host_b)]) + host_b + struct.pack("!H", echo_port))
                assert s.recv(10)[:2] == b"\x05\x00"
                s.sendall(b"hello")
                assert s.recv(64) == b"ECHO:hello"
            assert ("localhost", echo_port) in proxy.accepted_targets
    finally:
        echo_srv.close()


def test_http_connect_and_self_signed_https_proxy_tls_rejection() -> None:
    echo_srv, echo_port, _t = _start_echo_server()
    try:
        # Plain HTTP CONNECT with Basic auth
        with MockHttpProxyServer(auth_credentials=("u1", "p1")) as proxy:
            with socket.create_connection(("127.0.0.1", proxy.port), timeout=5) as s:
                s.sendall(f"CONNECT 127.0.0.1:{echo_port} HTTP/1.1\r\nHost: 127.0.0.1:{echo_port}\r\n\r\n".encode())
                assert b"407 Proxy Authentication Required" in s.recv(1024)

            tok = base64.b64encode(b"u1:p1").decode("ascii")
            with socket.create_connection(("127.0.0.1", proxy.port), timeout=5) as s:
                s.sendall(
                    f"CONNECT 127.0.0.1:{echo_port} HTTP/1.1\r\n"
                    f"Host: 127.0.0.1:{echo_port}\r\n"
                    f"Proxy-Authorization: Basic {tok}\r\n\r\n".encode()
                )
                assert b"200 Connection Established" in s.recv(1024)
                s.sendall(b"http-connect")
                assert s.recv(64) == b"ECHO:http-connect"

        # HTTPS proxy with self-signed cert MUST fail strict TLS verification
        with MockHttpProxyServer(use_tls=True) as https_proxy:
            assert https_proxy.cert_path is not None
            strict_ctx = ssl.create_default_context()
            with (
                pytest.raises(ssl.SSLCertVerificationError),
                socket.create_connection(("127.0.0.1", https_proxy.port), timeout=5) as raw,
            ):
                strict_ctx.wrap_socket(raw, server_hostname="localhost")

            # Succeeds only when explicitly trusting the generated cert
            pinned_ctx = ssl.create_default_context(cafile=str(https_proxy.cert_path))
            with (
                socket.create_connection(("127.0.0.1", https_proxy.port), timeout=5) as raw,
                pinned_ctx.wrap_socket(raw, server_hostname="localhost") as tls_sock,
            ):
                tls_sock.sendall(
                    f"CONNECT 127.0.0.1:{echo_port} HTTP/1.1\r\nHost: 127.0.0.1:{echo_port}\r\n\r\n".encode()
                )
                assert b"200 Connection Established" in tls_sock.recv(1024)

        # Clean shutdown while client relay sockets are still open (no pending task leak)
        active_http = MockHttpProxyServer().start()
        s_http = socket.create_connection(("127.0.0.1", active_http.port), timeout=5)
        try:
            s_http.sendall(
                f"CONNECT 127.0.0.1:{echo_port} HTTP/1.1\r\nHost: 127.0.0.1:{echo_port}\r\n\r\n".encode()
            )
            assert b"200 Connection Established" in s_http.recv(1024)
            active_http.stop()
            assert len(active_http._client_tasks) == 0
        finally:
            s_http.close()

        active_socks = MockSocks5Server().start()
        s_socks = socket.create_connection(("127.0.0.1", active_socks.port), timeout=5)
        try:
            s_socks.sendall(b"\x05\x01\x00")
            assert s_socks.recv(2) == b"\x05\x00"
            s_socks.sendall(
                b"\x05\x01\x00\x01" + socket.inet_aton("127.0.0.1") + struct.pack("!H", echo_port)
            )
            assert s_socks.recv(10)[:2] == b"\x05\x00"
            active_socks.stop()
            assert len(active_socks._client_tasks) == 0
        finally:
            s_socks.close()
    finally:
        echo_srv.close()


def test_mock_ntp_server_clock_skew() -> None:
    with MockNtpServer(clock_skew_seconds=360.0) as ntp:
        req = bytearray(48)
        req[0] = (0 << 6) | (4 << 3) | 3  # VN=4, Mode=3 (client)
        client_tx = b"\x01\x02\x03\x04\x05\x06\x07\x08"
        req[40:48] = client_tx

        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as udp:
            udp.settimeout(5.0)
            udp.sendto(bytes(req), ("127.0.0.1", ntp.port))
            resp, _ = udp.recvfrom(48)

        assert len(resp) == 48
        assert (resp[0] & 0x07) == 4  # Mode=4 (server)
        assert ((resp[0] >> 3) & 0x07) == 4  # VN=4
        assert resp[1] == 1  # Stratum 1
        assert resp[24:32] == client_tx  # Origin == client Transmit

        tx_sec, _tx_frac = struct.unpack("!II", resp[40:48])
        server_unix = tx_sec - NTP_EPOCH_OFFSET
        skew = server_unix - time.time()
        assert 358.0 <= skew <= 362.0
        assert len(ntp.requests_received) == 1


def test_mock_update_server_valid_and_tampered() -> None:
    payload = b"#!/bin/sh\necho tdl-v9.9.9\n"
    with MockUpdateServer(tag_name="v9.9.9", payload_bytes=payload) as srv:
        with urllib.request.urlopen(f"{srv.base_url}/repos/beautifulrem/tdl-next/releases/latest", timeout=5) as resp:
            meta = json.loads(resp.read().decode("utf-8"))
        assert meta["tag_name"] == "v9.9.9"
        assets = {a["name"]: a["browser_download_url"] for a in meta["assets"]}
        assert "tdl_MacOS_arm64.tar.gz" in assets
        assert "tdl_checksums.txt" in assets

        with urllib.request.urlopen(assets["tdl_MacOS_arm64.tar.gz"], timeout=5) as r_tar:
            tar_bytes = r_tar.read()
        with urllib.request.urlopen(assets["tdl_checksums.txt"], timeout=5) as r_cs:
            cs_text = r_cs.read().decode("utf-8")

        expected_sha = {
            parts[1]: parts[0]
            for line in cs_text.strip().splitlines()
            for parts in [line.split()]
        }["tdl_MacOS_arm64.tar.gz"]
        assert hashlib.sha256(tar_bytes).hexdigest() == expected_sha
        with tarfile.open(fileobj=io.BytesIO(tar_bytes), mode="r:gz") as tf:
            extracted = tf.extractfile("tdl")
            assert extracted is not None
            assert extracted.read() == payload

    # Tampered checksum mode MUST fail verification
    with MockUpdateServer(tag_name="v9.9.9", tamper_checksum=True) as bad_srv:
        with urllib.request.urlopen(f"{bad_srv.base_url}/downloads/tdl_MacOS_arm64.tar.gz", timeout=5) as r1:
            raw = r1.read()
        with urllib.request.urlopen(f"{bad_srv.base_url}/downloads/tdl_checksums.txt", timeout=5) as r2:
            cs = r2.read().decode("utf-8")
        listed_sha = {
            parts[1]: parts[0]
            for line in cs.strip().splitlines()
            for parts in [line.split()]
        }["tdl_MacOS_arm64.tar.gz"]
        assert hashlib.sha256(raw).hexdigest() != listed_sha


def test_https_proxy_stop_with_active_tls_tunnels() -> None:
    echo_srv, echo_port, _t = _start_echo_server()
    tls_socks: list[ssl.SSLSocket] = []
    try:
        proxy = MockHttpProxyServer(use_tls=True).start()
        assert proxy.cert_path is not None
        pinned_ctx = ssl.create_default_context(cafile=str(proxy.cert_path))
        for _ in range(3):
            raw = socket.create_connection(("127.0.0.1", proxy.port), timeout=5)
            ts = pinned_ctx.wrap_socket(raw, server_hostname="localhost")
            ts.sendall(
                f"CONNECT 127.0.0.1:{echo_port} HTTP/1.1\r\nHost: 127.0.0.1:{echo_port}\r\n\r\n".encode()
            )
            assert b"200 Connection Established" in ts.recv(1024)
            tls_socks.append(ts)

        t0 = time.monotonic()
        proxy.stop()
        elapsed = time.monotonic() - t0
        assert elapsed < 2.0, f"HTTPS proxy stop() took {elapsed:.3f}s with active TLS tunnels"
        assert len(proxy._client_tasks) == 0
    finally:
        for ts in tls_socks:
            ts.close()
        echo_srv.close()


def test_proxy_and_update_server_immediate_partial_handshake_stop_race() -> None:
    for _ in range(25):
        hp = MockHttpProxyServer(use_tls=False).start()
        s_http = socket.create_connection(("127.0.0.1", hp.port), timeout=5)
        try:
            s_http.sendall(b"CON")
            t0 = time.monotonic()
            hp.stop()
            assert time.monotonic() - t0 < 2.0
            assert len(hp._client_tasks) == 0
        finally:
            s_http.close()

        hp_tls = MockHttpProxyServer(use_tls=True).start()
        s_https = socket.create_connection(("127.0.0.1", hp_tls.port), timeout=5)
        try:
            s_https.sendall(b"\x16\x03\x01")
            t0 = time.monotonic()
            hp_tls.stop()
            assert time.monotonic() - t0 < 2.0
            assert len(hp_tls._client_tasks) == 0
        finally:
            s_https.close()

        socks = MockSocks5Server().start()
        s_socks = socket.create_connection(("127.0.0.1", socks.port), timeout=5)
        try:
            s_socks.sendall(b"\x05")
            t0 = time.monotonic()
            socks.stop()
            assert time.monotonic() - t0 < 2.0
            assert len(socks._client_tasks) == 0
        finally:
            s_socks.close()

        upd = MockUpdateServer(use_tls=True).start()
        s_upd = socket.create_connection(("127.0.0.1", upd.port), timeout=5)
        try:
            s_upd.sendall(b"\x16\x03\x01")
            t0 = time.monotonic()
            upd.stop()
            assert time.monotonic() - t0 < 2.0
        finally:
            s_upd.close()


def test_mock_update_server_stop_with_stalled_download() -> None:
    payload_8m = hashlib.shake_256(b"stalled-8m-asset").digest(8 * 1024 * 1024)
    for use_tls in (False, True):
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            srv = MockUpdateServer(payload_bytes=payload_8m, use_tls=use_tls).start()
            assert len(srv._assets["tdl_MacOS_arm64.tar.gz"]) >= 8 * 1024 * 1024
            raw = socket.create_connection(("127.0.0.1", srv.port), timeout=5)
            conn: socket.socket | ssl.SSLSocket = raw
            try:
                if use_tls:
                    assert srv.cert_path is not None
                    ctx = ssl.create_default_context(cafile=str(srv.cert_path))
                    conn = ctx.wrap_socket(raw, server_hostname="localhost")
                conn.sendall(
                    f"GET /downloads/tdl_MacOS_arm64.tar.gz HTTP/1.1\r\n"
                    f"Host: 127.0.0.1:{srv.port}\r\n\r\n".encode()
                )
                head = conn.recv(1024)
                assert len(head) > 0
                t0 = time.monotonic()
                srv.stop()
                elapsed = time.monotonic() - t0
                assert elapsed < 2.0, (
                    f"MockUpdateServer(use_tls={use_tls}).stop() took {elapsed:.3f}s on stalled download"
                )
            finally:
                conn.close()
                if conn is not raw:
                    raw.close()
        assert caught == [], f"Unexpected warnings for use_tls={use_tls}: {[str(w.message) for w in caught]}"


def _start_eof_echo_server() -> tuple[socket.socket, int]:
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

            def _handle(c: socket.socket) -> None:
                with c:
                    chunks: list[bytes] = []
                    while True:
                        data = c.recv(65536)
                        if not data:
                            break
                        chunks.append(data)
                    c.sendall(b"".join(chunks))

            threading.Thread(target=_handle, args=(conn,), daemon=True).start()

    threading.Thread(target=_run, daemon=True).start()
    return srv, port


def _start_framed_half_close_server() -> tuple[socket.socket, int]:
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

            def _handle(c: socket.socket) -> None:
                with c:
                    hdr = bytearray()
                    while len(hdr) < 4:
                        chunk = c.recv(4 - len(hdr))
                        if not chunk:
                            return
                        hdr.extend(chunk)
                    size = struct.unpack("!I", bytes(hdr))[0]
                    buf = bytearray()
                    while len(buf) < size:
                        chunk = c.recv(size - len(buf))
                        if not chunk:
                            return
                        buf.extend(chunk)
                    c.sendall(bytes(buf))
                    c.shutdown(socket.SHUT_WR)

            threading.Thread(target=_handle, args=(conn,), daemon=True).start()

    threading.Thread(target=_run, daemon=True).start()
    return srv, port


def _wait_tasks_empty(tasks: set[object], timeout: float = 1.0) -> None:
    deadline = time.monotonic() + timeout
    while tasks and time.monotonic() < deadline:
        time.sleep(0.01)


def test_proxy_tcp_half_close_relays_full_response() -> None:
    eof_srv, eof_port = _start_eof_echo_server()
    framed_srv, framed_port = _start_framed_half_close_server()
    payload_128k = hashlib.shake_256(b"half-close-128k").digest(128 * 1024)
    try:
        # 1. SOCKS5 client SHUT_WR must not close target read side before 128 KiB response arrives
        with MockSocks5Server() as socks:
            with socket.create_connection(("127.0.0.1", socks.port), timeout=5) as s:
                s.sendall(b"\x05\x01\x00")
                assert s.recv(2) == b"\x05\x00"
                s.sendall(
                    b"\x05\x01\x00\x01" + socket.inet_aton("127.0.0.1") + struct.pack("!H", eof_port)
                )
                assert s.recv(10)[:2] == b"\x05\x00"
                s.sendall(payload_128k)
                s.shutdown(socket.SHUT_WR)
                got = bytearray()
                while True:
                    chunk = s.recv(65536)
                    if not chunk:
                        break
                    got.extend(chunk)
                assert bytes(got) == payload_128k
            _wait_tasks_empty(socks._client_tasks)
            assert len(socks._client_tasks) == 0
        assert len(socks._client_tasks) == 0

        # 2. Plain HTTP CONNECT client SHUT_WR must relay full 128 KiB target response
        with MockHttpProxyServer(use_tls=False) as http_proxy:
            with socket.create_connection(("127.0.0.1", http_proxy.port), timeout=5) as s:
                s.sendall(
                    f"CONNECT 127.0.0.1:{eof_port} HTTP/1.1\r\n"
                    f"Host: 127.0.0.1:{eof_port}\r\n\r\n".encode()
                )
                assert b"200 Connection Established" in s.recv(1024)
                s.sendall(payload_128k)
                s.shutdown(socket.SHUT_WR)
                got = bytearray()
                while True:
                    chunk = s.recv(65536)
                    if not chunk:
                        break
                    got.extend(chunk)
                assert bytes(got) == payload_128k
            _wait_tasks_empty(http_proxy._client_tasks)
            assert len(http_proxy._client_tasks) == 0
        assert len(http_proxy._client_tasks) == 0

        # 3. HTTPS CONNECT proxy (outer TLS where can_write_eof() is False) with target SHUT_WR
        with MockHttpProxyServer(use_tls=True) as https_proxy:
            assert https_proxy.cert_path is not None
            pinned_ctx = ssl.create_default_context(cafile=str(https_proxy.cert_path))
            with (
                socket.create_connection(("127.0.0.1", https_proxy.port), timeout=5) as raw,
                pinned_ctx.wrap_socket(raw, server_hostname="localhost") as ts,
            ):
                ts.sendall(
                    f"CONNECT 127.0.0.1:{framed_port} HTTP/1.1\r\n"
                    f"Host: 127.0.0.1:{framed_port}\r\n\r\n".encode()
                )
                assert b"200 Connection Established" in ts.recv(1024)
                ts.sendall(struct.pack("!I", len(payload_128k)) + payload_128k)
                got = bytearray()
                while True:
                    chunk = ts.recv(65536)
                    if not chunk:
                        break
                    got.extend(chunk)
                assert bytes(got) == payload_128k
            _wait_tasks_empty(https_proxy._client_tasks)
            assert len(https_proxy._client_tasks) == 0
        assert len(https_proxy._client_tasks) == 0
    finally:
        eof_srv.close()
        framed_srv.close()


def test_https_proxy_ca_cert_pem_proxy_ca_env_and_ca_constraints() -> None:
    with MockHttpProxyServer(use_tls=False) as plain_proxy:
        assert plain_proxy.proxy_ca_env() == {}
        with pytest.raises(RuntimeError):
            _ = plain_proxy.ca_cert_pem

    with MockHttpProxyServer(use_tls=True) as https_proxy:
        env = https_proxy.proxy_ca_env()
        assert env == {"TDL_PROXY_CA": str(https_proxy.cert_path)}
        pem = https_proxy.ca_cert_pem
        assert "BEGIN CERTIFICATE" in pem
        cert = x509.load_pem_x509_certificate(pem.encode("ascii"))
        bc_ext = cert.extensions.get_extension_for_class(x509.BasicConstraints)
        assert bc_ext.critical is True
        assert bc_ext.value.ca is True
        ku_ext = cert.extensions.get_extension_for_class(x509.KeyUsage)
        assert ku_ext.critical is True
        assert ku_ext.value.key_cert_sign is True

    with MockUpdateServer(use_tls=True) as upd_tls:
        assert "BEGIN CERTIFICATE" in upd_tls.ca_cert_pem


def test_mock_update_server_ed25519_signatures_valid_and_tampered() -> None:
    # Default mode omits signature assets
    with MockUpdateServer(tag_name="v9.9.9") as plain_srv:
        with urllib.request.urlopen(
            f"{plain_srv.base_url}/repos/beautifulrem/tdl-next/releases/latest", timeout=5
        ) as resp:
            meta = json.loads(resp.read().decode("utf-8"))
        names = {a["name"] for a in meta["assets"]}
        assert "tdl_checksums.txt.sig" not in names
        assert "tdl_checksums.txt.asc" not in names
        with pytest.raises(urllib.error.HTTPError) as exc_info:
            urllib.request.urlopen(f"{plain_srv.base_url}/downloads/tdl_checksums.txt.sig", timeout=5)
        assert exc_info.value.code == 404

    # Opt-in include_signature=True verifies cleanly
    with MockUpdateServer(tag_name="v9.9.9", include_signature=True) as sig_srv:
        with urllib.request.urlopen(
            f"{sig_srv.base_url}/repos/beautifulrem/tdl-next/releases/latest", timeout=5
        ) as resp:
            meta = json.loads(resp.read().decode("utf-8"))
        assets = {a["name"]: a["browser_download_url"] for a in meta["assets"]}
        assert "tdl_checksums.txt.sig" in assets
        assert "tdl_checksums.txt.asc" in assets

        with urllib.request.urlopen(assets["tdl_checksums.txt"], timeout=5) as r_cs:
            cs_bytes = r_cs.read()
        with urllib.request.urlopen(assets["tdl_checksums.txt.sig"], timeout=5) as r_sig:
            sig_bytes = r_sig.read()
        with urllib.request.urlopen(assets["tdl_checksums.txt.asc"], timeout=5) as r_asc:
            asc_text = r_asc.read().decode("ascii")

        pub = ed25519.Ed25519PublicKey.from_public_bytes(sig_srv.signature_public_key_bytes)
        assert base64.b64decode(sig_srv.signature_public_key_b64) == sig_srv.signature_public_key_bytes
        assert "BEGIN PUBLIC KEY" in sig_srv.signature_public_key_pem
        pub.verify(sig_bytes, cs_bytes)

        asc_lines = [
            line.strip()
            for line in asc_text.splitlines()
            if line.strip() and not line.startswith("-----")
        ]
        pub.verify(base64.b64decode("".join(asc_lines)), cs_bytes)

    # tamper_signature=True fails Ed25519 verification
    with MockUpdateServer(tag_name="v9.9.9", include_signature=True, tamper_signature=True) as bad_sig_srv:
        with urllib.request.urlopen(f"{bad_sig_srv.base_url}/downloads/tdl_checksums.txt", timeout=5) as r_cs:
            cs_bytes = r_cs.read()
        with urllib.request.urlopen(f"{bad_sig_srv.base_url}/downloads/tdl_checksums.txt.sig", timeout=5) as r_sig:
            bad_sig = r_sig.read()
        with urllib.request.urlopen(f"{bad_sig_srv.base_url}/downloads/tdl_checksums.txt.asc", timeout=5) as r_asc:
            bad_asc = r_asc.read().decode("ascii")

        pub = ed25519.Ed25519PublicKey.from_public_bytes(bad_sig_srv.signature_public_key_bytes)
        with pytest.raises(InvalidSignature):
            pub.verify(bad_sig, cs_bytes)
        bad_asc_lines = [
            line.strip()
            for line in bad_asc.splitlines()
            if line.strip() and not line.startswith("-----")
        ]
        with pytest.raises(InvalidSignature):
            pub.verify(base64.b64decode("".join(bad_asc_lines)), cs_bytes)
