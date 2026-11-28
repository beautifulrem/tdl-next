from __future__ import annotations

import asyncio
import base64
import datetime as dt
import hashlib
import io
import ipaddress
import socket
import ssl
import struct
import tarfile
import tempfile
import threading
import time
import zipfile
from pathlib import Path
from typing import Any, Self

from aiohttp import web
from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ed25519, rsa
from cryptography.x509.oid import NameOID

NTP_EPOCH_OFFSET = 2_208_988_800  # 1900-01-01 to 1970-01-01 in seconds


class _LoopThread:
    """Runs an asyncio event loop on a background daemon thread."""

    def __init__(self, name: str) -> None:
        self._loop = asyncio.new_event_loop()
        self._thread = threading.Thread(target=self._run, name=name, daemon=True)
        self._started = False

    def _run(self) -> None:
        asyncio.set_event_loop(self._loop)
        self._loop.run_forever()

    def start(self) -> None:
        if not self._started:
            self._thread.start()
            self._started = True

    def call(self, coro: Any, timeout: float = 10.0) -> Any:
        self.start()
        fut = asyncio.run_coroutine_threadsafe(coro, self._loop)
        return fut.result(timeout=timeout)

    def stop(self, timeout: float = 5.0) -> None:
        if self._started:
            self._loop.call_soon_threadsafe(self._loop.stop)
            self._thread.join(timeout=timeout)
            self._loop.close()
            self._started = False


async def _relay_streams(
    reader_a: asyncio.StreamReader,
    writer_a: asyncio.StreamWriter,
    reader_b: asyncio.StreamReader,
    writer_b: asyncio.StreamWriter,
) -> None:
    async def _pipe(src: asyncio.StreamReader, dst: asyncio.StreamWriter) -> None:
        cancelled = False
        eof = False
        try:
            while True:
                data = await src.read(65536)
                if not data:
                    eof = True
                    break
                dst.write(data)
                await dst.drain()
        except asyncio.CancelledError:
            cancelled = True
        except OSError:
            pass
        finally:
            try:
                if cancelled:
                    dst.transport.abort()
                elif eof and dst.can_write_eof():
                    dst.write_eof()
                elif not dst.is_closing():
                    dst.close()
            except (OSError, NotImplementedError, RuntimeError):
                pass

    await asyncio.gather(_pipe(reader_a, writer_b), _pipe(reader_b, writer_a))


async def _shutdown_asyncio_server(
    server: asyncio.Server, client_tasks: set[asyncio.Task[Any]]
) -> None:
    loop = asyncio.get_running_loop()
    for sock in getattr(server, "sockets", None) or ():
        try:
            loop.remove_reader(sock.fileno())
        except (NotImplementedError, ValueError, OSError):
            pass
    # Let any already-queued _accept_connection2 tasks attach before server.close() clears _sockets.
    await asyncio.sleep(0)
    server.close()
    server.abort_clients()
    for _ in range(3):
        tasks = list(client_tasks)
        for t in tasks:
            t.cancel()
        if tasks:
            await asyncio.gather(*tasks, return_exceptions=True)
        await asyncio.sleep(0)
        if not client_tasks:
            break
    server.abort_clients()
    await server.wait_closed()


def _generate_self_signed_cert_files(tmp_dir: Path) -> tuple[Path, Path]:
    key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    subject = issuer = x509.Name(
        [x509.NameAttribute(NameOID.COMMON_NAME, "tdl-mock-proxy.local")]
    )
    now = dt.datetime.now(dt.UTC)
    cert = (
        x509.CertificateBuilder()
        .subject_name(subject)
        .issuer_name(issuer)
        .public_key(key.public_key())
        .serial_number(x509.random_serial_number())
        .not_valid_before(now - dt.timedelta(hours=1))
        .not_valid_after(now + dt.timedelta(days=7))
        .add_extension(
            x509.BasicConstraints(ca=True, path_length=None),
            critical=True,
        )
        .add_extension(
            x509.KeyUsage(
                digital_signature=True,
                content_commitment=False,
                key_encipherment=True,
                data_encipherment=False,
                key_agreement=False,
                key_cert_sign=True,
                crl_sign=False,
                encipher_only=False,
                decipher_only=False,
            ),
            critical=True,
        )
        .add_extension(
            x509.SubjectAlternativeName(
                [
                    x509.DNSName("localhost"),
                    x509.IPAddress(ipaddress.ip_address("127.0.0.1")),
                ]
            ),
            critical=False,
        )
        .sign(key, hashes.SHA256())
    )
    cert_path = tmp_dir / "proxy_cert.pem"
    key_path = tmp_dir / "proxy_key.pem"
    cert_path.write_bytes(cert.public_bytes(serialization.Encoding.PEM))
    key_path.write_bytes(
        key.private_bytes(
            serialization.Encoding.PEM,
            serialization.PrivateFormat.PKCS8,
            serialization.NoEncryption(),
        )
    )
    return cert_path, key_path


class MockSocks5Server:
    """RFC 1928 / RFC 1929 SOCKS5 proxy server on 127.0.0.1:<ephemeral>."""

    def __init__(
        self,
        *,
        host: str = "127.0.0.1",
        port: int = 0,
        auth_credentials: tuple[str, str] | None = None,
    ) -> None:
        self.host = host
        self.requested_port = port
        self.port: int = 0
        self.auth_credentials = auth_credentials
        self.fail_auth: bool = False
        self.inject_reply_code: int | None = None
        self.accepted_targets: list[tuple[str, int]] = []
        self.auth_attempts: list[tuple[str, str, bool]] = []
        self._loop_thread = _LoopThread("MockSocks5")
        self._server: asyncio.Server | None = None
        self._client_tasks: set[asyncio.Task[Any]] = set()
        self._closing: bool = False

    @property
    def url(self) -> str:
        if self.auth_credentials:
            user, pwd = self.auth_credentials
            return f"socks5://{user}:{pwd}@{self.host}:{self.port}"
        return f"socks5://{self.host}:{self.port}"

    def start(self) -> MockSocks5Server:
        self._loop_thread.call(self._async_start())
        return self

    def stop(self) -> None:
        if self._server is not None:
            self._loop_thread.call(self._async_stop())
        self._loop_thread.stop()

    def __enter__(self) -> Self:
        return self.start()

    def __exit__(self, *exc: object) -> None:
        self.stop()

    def _on_client(
        self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        if self._closing:
            writer.transport.abort()
            return
        task = asyncio.create_task(self._handle_client(reader, writer))
        self._client_tasks.add(task)
        task.add_done_callback(self._client_tasks.discard)

    async def _async_start(self) -> None:
        self._closing = False
        self._server = await asyncio.start_server(
            self._on_client, self.host, self.requested_port
        )
        sock = self._server.sockets[0]
        self.port = int(sock.getsockname()[1])

    async def _async_stop(self) -> None:
        if self._server is not None:
            self._closing = True
            await _shutdown_asyncio_server(self._server, self._client_tasks)
            self._server = None

    async def _handle_client(
        self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        remote_writer: asyncio.StreamWriter | None = None
        try:
            header = await reader.readexactly(2)
            ver, nmethods = header[0], header[1]
            if ver != 0x05:
                return
            methods = await reader.readexactly(nmethods)

            if self.auth_credentials is not None:
                if 0x02 not in methods:
                    writer.write(b"\x05\xff")
                    await writer.drain()
                    return
                writer.write(b"\x05\x02")
                await writer.drain()

                # RFC 1929 subnegotiation: VER=0x01 ULEN UNAME PLEN PASSWD
                sub = await reader.readexactly(2)
                if sub[0] != 0x01:
                    writer.write(b"\x01\x01")
                    await writer.drain()
                    return
                uname = (await reader.readexactly(sub[1])).decode("utf-8", errors="replace")
                plen_b = await reader.readexactly(1)
                passwd = (await reader.readexactly(plen_b[0])).decode("utf-8", errors="replace")
                ok = (
                    not self.fail_auth
                    and (uname, passwd) == self.auth_credentials
                )
                self.auth_attempts.append((uname, passwd, ok))
                if not ok:
                    writer.write(b"\x01\x01")
                    await writer.drain()
                    return
                writer.write(b"\x01\x00")
                await writer.drain()
            else:
                if 0x00 not in methods:
                    writer.write(b"\x05\xff")
                    await writer.drain()
                    return
                writer.write(b"\x05\x00")
                await writer.drain()

            req_hdr = await reader.readexactly(4)
            req_ver, cmd, _rsv, atyp = req_hdr
            if req_ver != 0x05 or cmd != 0x01:
                writer.write(b"\x05\x07\x00\x01\x00\x00\x00\x00\x00\x00")
                await writer.drain()
                return

            if atyp == 0x01:
                dst_host = socket.inet_ntop(socket.AF_INET, await reader.readexactly(4))
            elif atyp == 0x03:
                dlen = (await reader.readexactly(1))[0]
                dst_host = (await reader.readexactly(dlen)).decode("utf-8", errors="replace")
            elif atyp == 0x04:
                dst_host = socket.inet_ntop(socket.AF_INET6, await reader.readexactly(16))
            else:
                writer.write(b"\x05\x08\x00\x01\x00\x00\x00\x00\x00\x00")
                await writer.drain()
                return

            dst_port = struct.unpack("!H", await reader.readexactly(2))[0]

            if self.inject_reply_code is not None:
                writer.write(
                    bytes([0x05, self.inject_reply_code & 0xFF, 0x00, 0x01])
                    + b"\x00\x00\x00\x00\x00\x00"
                )
                await writer.drain()
                return

            try:
                remote_reader, remote_writer = await asyncio.open_connection(
                    dst_host, dst_port
                )
            except OSError:
                writer.write(b"\x05\x05\x00\x01\x00\x00\x00\x00\x00\x00")
                await writer.drain()
                return

            self.accepted_targets.append((dst_host, dst_port))
            writer.write(b"\x05\x00\x00\x01\x7f\x00\x00\x01\x00\x00")
            await writer.drain()
            await _relay_streams(reader, writer, remote_reader, remote_writer)
        except (asyncio.IncompleteReadError, OSError, asyncio.CancelledError):
            pass
        finally:
            try:
                if self._closing:
                    writer.transport.abort()
                elif not writer.is_closing():
                    writer.close()
            except (OSError, RuntimeError):
                pass
            if remote_writer is not None:
                try:
                    if self._closing:
                        remote_writer.transport.abort()
                    elif not remote_writer.is_closing():
                        remote_writer.close()
                except (OSError, RuntimeError):
                    pass


class MockHttpProxyServer:
    """HTTP CONNECT proxy (and optional self-signed TLS HTTPS proxy) on 127.0.0.1:<ephemeral>."""

    def __init__(
        self,
        *,
        host: str = "127.0.0.1",
        port: int = 0,
        auth_credentials: tuple[str, str] | None = None,
        use_tls: bool = False,
    ) -> None:
        self.host = host
        self.requested_port = port
        self.port: int = 0
        self.auth_credentials = auth_credentials
        self.use_tls = use_tls
        self.accepted_targets: list[tuple[str, int]] = []
        self._loop_thread = _LoopThread("MockHttpProxy")
        self._server: asyncio.Server | None = None
        self._client_tasks: set[asyncio.Task[Any]] = set()
        self._closing: bool = False
        self._tmp_dir: tempfile.TemporaryDirectory[str] | None = None
        self.cert_path: Path | None = None

    @property
    def url(self) -> str:
        scheme = "https" if self.use_tls else "http"
        if self.auth_credentials:
            user, pwd = self.auth_credentials
            return f"{scheme}://{user}:{pwd}@{self.host}:{self.port}"
        return f"{scheme}://{self.host}:{self.port}"

    @property
    def ca_cert_pem(self) -> str:
        if not self.use_tls or self.cert_path is None:
            raise RuntimeError("MockHttpProxyServer has no TLS certificate (use_tls=False or not started)")
        return self.cert_path.read_text(encoding="utf-8")

    def proxy_ca_env(self) -> dict[str, str]:
        if self.use_tls and self.cert_path is not None:
            return {"TDL_PROXY_CA": str(self.cert_path)}
        return {}

    def start(self) -> MockHttpProxyServer:
        self._loop_thread.call(self._async_start())
        return self

    def stop(self) -> None:
        if self._server is not None:
            self._loop_thread.call(self._async_stop())
        self._loop_thread.stop()
        if self._tmp_dir is not None:
            self._tmp_dir.cleanup()
            self._tmp_dir = None

    def __enter__(self) -> Self:
        return self.start()

    def __exit__(self, *exc: object) -> None:
        self.stop()

    def _on_client(
        self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        if self._closing:
            writer.transport.abort()
            return
        task = asyncio.create_task(self._handle_client(reader, writer))
        self._client_tasks.add(task)
        task.add_done_callback(self._client_tasks.discard)

    async def _async_start(self) -> None:
        self._closing = False
        ssl_ctx: ssl.SSLContext | None = None
        if self.use_tls:
            self._tmp_dir = tempfile.TemporaryDirectory(prefix="tdl_mock_https_proxy_")
            cert_path, key_path = _generate_self_signed_cert_files(Path(self._tmp_dir.name))
            self.cert_path = cert_path
            ssl_ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            ssl_ctx.load_cert_chain(certfile=str(cert_path), keyfile=str(key_path))

        self._server = await asyncio.start_server(
            self._on_client, self.host, self.requested_port, ssl=ssl_ctx
        )
        sock = self._server.sockets[0]
        self.port = int(sock.getsockname()[1])

    async def _async_stop(self) -> None:
        if self._server is not None:
            self._closing = True
            await _shutdown_asyncio_server(self._server, self._client_tasks)
            self._server = None

    async def _handle_client(
        self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        remote_writer: asyncio.StreamWriter | None = None
        try:
            raw_hdr = await reader.readuntil(b"\r\n\r\n")

            lines = raw_hdr.decode("latin-1").split("\r\n")
            if not lines or not lines[0]:
                return
            parts = lines[0].split()
            if len(parts) < 2 or parts[0].upper() != "CONNECT":
                writer.write(b"HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\n\r\n")
                await writer.drain()
                return

            headers: dict[str, str] = {}
            for line in lines[1:]:
                if ":" in line:
                    k, v = line.split(":", 1)
                    headers[k.strip().lower()] = v.strip()

            if self.auth_credentials is not None:
                expected_token = base64.b64encode(
                    f"{self.auth_credentials[0]}:{self.auth_credentials[1]}".encode()
                ).decode("ascii")
                auth_hdr = headers.get("proxy-authorization", "")
                if auth_hdr != f"Basic {expected_token}":
                    writer.write(
                        b"HTTP/1.1 407 Proxy Authentication Required\r\n"
                        b'Proxy-Authenticate: Basic realm="mock"\r\n'
                        b"Connection: close\r\n\r\n"
                    )
                    await writer.drain()
                    return

            target = parts[1]
            if target.startswith("["):
                host_part, _, port_part = target[1:].partition("]:")
            else:
                host_part, _, port_part = target.rpartition(":")
            try:
                dst_port = int(port_part)
            except ValueError:
                writer.write(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n")
                await writer.drain()
                return

            try:
                remote_reader, remote_writer = await asyncio.open_connection(host_part, dst_port)
            except OSError:
                writer.write(b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n")
                await writer.drain()
                return

            self.accepted_targets.append((host_part, dst_port))
            writer.write(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            await writer.drain()
            await _relay_streams(reader, writer, remote_reader, remote_writer)
        except (
            asyncio.IncompleteReadError,
            asyncio.LimitOverrunError,
            OSError,
            asyncio.CancelledError,
        ):
            pass
        finally:
            try:
                if self._closing:
                    writer.transport.abort()
                elif not writer.is_closing():
                    writer.close()
            except (OSError, RuntimeError):
                pass
            if remote_writer is not None:
                try:
                    if self._closing:
                        remote_writer.transport.abort()
                    elif not remote_writer.is_closing():
                        remote_writer.close()
                except (OSError, RuntimeError):
                    pass


class _NtpUdpProtocol(asyncio.DatagramProtocol):
    def __init__(self, owner: MockNtpServer) -> None:
        self.owner = owner
        self.transport: asyncio.DatagramTransport | None = None

    def connection_made(self, transport: asyncio.BaseTransport) -> None:
        self.transport = transport  # type: ignore[assignment]

    def datagram_received(self, data: bytes, addr: tuple[str, int]) -> None:
        if len(data) < 48 or self.transport is None:
            return
        self.owner.requests_received.append(data)
        first = data[0]
        vn = (first >> 3) & 0x07
        if vn not in (3, 4):
            vn = 4
        client_tx = data[40:48]

        now_ntp = time.time() + self.owner.clock_skew_seconds + NTP_EPOCH_OFFSET
        sec = int(now_ntp) & 0xFFFFFFFF
        frac = int((now_ntp - int(now_ntp)) * (1 << 32)) & 0xFFFFFFFF
        ts_bytes = struct.pack("!II", sec, frac)

        resp = bytearray(48)
        resp[0] = (0 << 6) | (vn << 3) | 4  # LI=0, VN=vn, Mode=4 (server)
        resp[1] = 1  # Stratum 1
        resp[2] = data[2] or 4  # Poll
        resp[3] = 0xEC  # Precision (-20)
        resp[4:8] = b"\x00\x00\x00\x01"  # Root delay
        resp[8:12] = b"\x00\x00\x00\x01"  # Root dispersion
        resp[12:16] = b"LOCL"  # Reference ID
        resp[16:24] = ts_bytes  # Reference timestamp
        resp[24:32] = client_tx  # Origin timestamp == client's transmit timestamp
        resp[32:40] = ts_bytes  # Receive timestamp
        resp[40:48] = ts_bytes  # Transmit timestamp
        self.transport.sendto(bytes(resp), addr)


class MockNtpServer:
    """UDP RFC 5905 SNTP v3/v4 server with configurable clock skew."""

    def __init__(
        self,
        *,
        host: str = "127.0.0.1",
        port: int = 0,
        clock_skew_seconds: float = 0.0,
    ) -> None:
        self.host = host
        self.requested_port = port
        self.port: int = 0
        self.clock_skew_seconds = clock_skew_seconds
        self.requests_received: list[bytes] = []
        self._loop_thread = _LoopThread("MockNtp")
        self._transport: asyncio.DatagramTransport | None = None

    @property
    def addr(self) -> str:
        return f"{self.host}:{self.port}"

    def start(self) -> MockNtpServer:
        self._loop_thread.call(self._async_start())
        return self

    def stop(self) -> None:
        if self._transport is not None:
            self._loop_thread.call(self._async_stop())
        self._loop_thread.stop()

    def __enter__(self) -> Self:
        return self.start()

    def __exit__(self, *exc: object) -> None:
        self.stop()

    async def _async_start(self) -> None:
        loop = asyncio.get_running_loop()
        transport, _proto = await loop.create_datagram_endpoint(
            lambda: _NtpUdpProtocol(self),
            local_addr=(self.host, self.requested_port),
        )
        self._transport = transport
        sock = transport.get_extra_info("socket")
        self.port = int(sock.getsockname()[1])

    async def _async_stop(self) -> None:
        if self._transport is not None:
            self._transport.close()
            self._transport = None
            await asyncio.sleep(0)


def _build_tar_gz_asset(binary_name: str, content: bytes) -> bytes:
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as tf:
        info = tarfile.TarInfo(name=binary_name)
        info.size = len(content)
        info.mode = 0o755
        tf.addfile(info, io.BytesIO(content))
    return buf.getvalue()


def _build_zip_asset(binary_name: str, content: bytes) -> bytes:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, mode="w", compression=zipfile.ZIP_DEFLATED) as zf:
        zf.writestr(binary_name, content)
    return buf.getvalue()


class MockUpdateServer:
    """Local HTTP/HTTPS mock GitHub Releases server for `beautifulrem/tdl-next` self-update."""

    DEFAULT_ASSET_NAMES = (
        "tdl_MacOS_arm64.tar.gz",
        "tdl_MacOS_64bit.tar.gz",
        "tdl_Linux_64bit.tar.gz",
        "tdl_Linux_arm64.tar.gz",
        "tdl_Windows_64bit.zip",
    )

    def __init__(
        self,
        *,
        host: str = "127.0.0.1",
        port: int = 0,
        tag_name: str = "v9.9.9",
        payload_bytes: bytes = b"#!/bin/sh\necho mock-tdl-v9.9.9\n",
        tamper_checksum: bool = False,
        tamper_archive: bool = False,
        include_signature: bool = False,
        tamper_signature: bool = False,
        return_404: bool = False,
        use_tls: bool = False,
    ) -> None:
        self.host = host
        self.requested_port = port
        self.port: int = 0
        self.tag_name = tag_name
        self.payload_bytes = payload_bytes
        self.tamper_checksum = tamper_checksum
        self.tamper_archive = tamper_archive
        self.include_signature = include_signature
        self.tamper_signature = tamper_signature
        self.return_404 = return_404
        self.use_tls = use_tls
        self.requests: list[tuple[str, str]] = []
        self._assets: dict[str, bytes] = {}
        self._checksums_txt: str = ""
        self._signing_key = ed25519.Ed25519PrivateKey.generate()
        self._verify_key = self._signing_key.public_key()
        self._signature_sig: bytes = b""
        self._signature_asc: bytes = b""
        self._loop_thread = _LoopThread("MockUpdate")
        self._runner: web.AppRunner | None = None
        self._site: web.TCPSite | None = None
        self._tmp_dir: tempfile.TemporaryDirectory[str] | None = None
        self.cert_path: Path | None = None
        self._rebuild_assets()

    def _rebuild_assets(self) -> None:
        assets: dict[str, bytes] = {}
        checksum_lines: list[str] = []
        for name in self.DEFAULT_ASSET_NAMES:
            if name.endswith(".zip"):
                raw = _build_zip_asset("tdl.exe", self.payload_bytes)
            else:
                raw = _build_tar_gz_asset("tdl", self.payload_bytes)
            digest = hashlib.sha256(raw).hexdigest()
            if self.tamper_checksum:
                digest = ("0" if digest[0] != "0" else "1") + digest[1:]
            if self.tamper_archive:
                if name.endswith(".zip"):
                    raw = _build_zip_asset("tdl.exe", b"TAMPERED_BINARY")
                else:
                    raw = _build_tar_gz_asset("tdl", b"TAMPERED_BINARY")
            assets[name] = raw
            checksum_lines.append(f"{digest}  {name}")
        self._assets = assets
        self._checksums_txt = "\n".join(checksum_lines) + "\n"
        if self.include_signature:
            sig = self._signing_key.sign(self._checksums_txt.encode("utf-8"))
            if self.tamper_signature:
                sig = bytes([sig[0] ^ 0xFF]) + sig[1:]
            self._signature_sig = sig
            b64 = base64.b64encode(sig).decode("ascii")
            self._signature_asc = (
                "-----BEGIN TDL ED25519 SIGNATURE-----\n"
                f"{b64}\n"
                "-----END TDL ED25519 SIGNATURE-----\n"
            ).encode("ascii")
        else:
            self._signature_sig = b""
            self._signature_asc = b""

    @property
    def base_url(self) -> str:
        scheme = "https" if self.use_tls else "http"
        return f"{scheme}://{self.host}:{self.port}"

    @property
    def ca_cert_pem(self) -> str:
        if not self.use_tls or self.cert_path is None:
            raise RuntimeError("MockUpdateServer has no TLS certificate (use_tls=False or not started)")
        return self.cert_path.read_text(encoding="utf-8")

    @property
    def signature_public_key_bytes(self) -> bytes:
        return self._verify_key.public_bytes(
            serialization.Encoding.Raw,
            serialization.PublicFormat.Raw,
        )

    @property
    def signature_public_key_pem(self) -> str:
        return self._verify_key.public_bytes(
            serialization.Encoding.PEM,
            serialization.PublicFormat.SubjectPublicKeyInfo,
        ).decode("ascii")

    @property
    def signature_public_key_b64(self) -> str:
        return base64.b64encode(self.signature_public_key_bytes).decode("ascii")

    def start(self) -> MockUpdateServer:
        self._rebuild_assets()
        self._loop_thread.call(self._async_start())
        return self

    def stop(self) -> None:
        if self._runner is not None:
            self._loop_thread.call(self._async_stop())
        self._loop_thread.stop()
        if self._tmp_dir is not None:
            self._tmp_dir.cleanup()
            self._tmp_dir = None

    def __enter__(self) -> Self:
        return self.start()

    def __exit__(self, *exc: object) -> None:
        self.stop()

    def _release_payload(self, owner: str, repo: str, tag: str) -> dict[str, Any]:
        assets_json: list[dict[str, Any]] = []
        for name, raw in self._assets.items():
            assets_json.append(
                {
                    "name": name,
                    "browser_download_url": f"{self.base_url}/downloads/{name}",
                    "size": len(raw),
                    "content_type": "application/octet-stream",
                }
            )
        assets_json.append(
            {
                "name": "tdl_checksums.txt",
                "browser_download_url": f"{self.base_url}/downloads/tdl_checksums.txt",
                "size": len(self._checksums_txt.encode("utf-8")),
                "content_type": "text/plain",
            }
        )
        if self.include_signature:
            assets_json.append(
                {
                    "name": "tdl_checksums.txt.sig",
                    "browser_download_url": f"{self.base_url}/downloads/tdl_checksums.txt.sig",
                    "size": len(self._signature_sig),
                    "content_type": "application/octet-stream",
                }
            )
            assets_json.append(
                {
                    "name": "tdl_checksums.txt.asc",
                    "browser_download_url": f"{self.base_url}/downloads/tdl_checksums.txt.asc",
                    "size": len(self._signature_asc),
                    "content_type": "text/plain",
                }
            )
        return {
            "tag_name": tag,
            "name": f"{owner}/{repo} {tag}",
            "draft": False,
            "prerelease": False,
            "assets": assets_json,
        }

    async def _handle_latest(self, request: web.Request) -> web.Response:
        self.requests.append((request.method, request.path))
        if self.return_404:
            return web.json_response({"message": "Not Found"}, status=404)
        owner = request.match_info["owner"]
        repo = request.match_info["repo"]
        return web.json_response(self._release_payload(owner, repo, self.tag_name))

    async def _handle_tag(self, request: web.Request) -> web.Response:
        self.requests.append((request.method, request.path))
        if self.return_404:
            return web.json_response({"message": "Not Found"}, status=404)
        owner = request.match_info["owner"]
        repo = request.match_info["repo"]
        tag = request.match_info["tag"]
        return web.json_response(self._release_payload(owner, repo, tag))

    async def _handle_download(self, request: web.Request) -> web.Response:
        self.requests.append((request.method, request.path))
        filename = request.match_info["filename"]
        if filename == "tdl_checksums.txt":
            return web.Response(
                text=self._checksums_txt,
                content_type="text/plain",
            )
        if self.include_signature and filename == "tdl_checksums.txt.sig":
            return web.Response(
                body=self._signature_sig,
                content_type="application/octet-stream",
            )
        if self.include_signature and filename == "tdl_checksums.txt.asc":
            return web.Response(
                body=self._signature_asc,
                content_type="text/plain",
            )
        raw = self._assets.get(filename)
        if raw is None:
            return web.Response(text="Not Found", status=404)
        return web.Response(body=raw, content_type="application/octet-stream")

    async def _async_start(self) -> None:
        app = web.Application()
        app.router.add_get("/repos/{owner}/{repo}/releases/latest", self._handle_latest)
        app.router.add_get("/repos/{owner}/{repo}/releases/tags/{tag}", self._handle_tag)
        app.router.add_get("/downloads/{filename}", self._handle_download)
        self._runner = web.AppRunner(app, shutdown_timeout=0.05)
        await self._runner.setup()

        ssl_ctx: ssl.SSLContext | None = None
        if self.use_tls:
            self._tmp_dir = tempfile.TemporaryDirectory(prefix="tdl_mock_update_")
            cert_path, key_path = _generate_self_signed_cert_files(Path(self._tmp_dir.name))
            self.cert_path = cert_path
            ssl_ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            ssl_ctx.load_cert_chain(certfile=str(cert_path), keyfile=str(key_path))

        self._site = web.TCPSite(
            self._runner, self.host, self.requested_port, ssl_context=ssl_ctx
        )
        await self._site.start()
        sockets = self._site._server.sockets  # type: ignore[union-attr]
        self.port = int(sockets[0].getsockname()[1])

    async def _async_stop(self) -> None:
        server = getattr(self._site, "_server", None) if self._site is not None else None
        if server is not None:
            loop = asyncio.get_running_loop()
            for sock in getattr(server, "sockets", None) or ():
                try:
                    loop.remove_reader(sock.fileno())
                except (NotImplementedError, ValueError, OSError):
                    pass
            await asyncio.sleep(0)
            server.close()
            server.abort_clients()
            await asyncio.sleep(0)
        if self._runner is not None:
            await self._runner.cleanup()
            self._runner = None
        if server is not None:
            server.abort_clients()
            await asyncio.sleep(0)
            await server.wait_closed()
        self._site = None
