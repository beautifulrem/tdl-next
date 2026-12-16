from __future__ import annotations

import base64
import contextlib
import http.client
import tempfile
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from typing import Any, ClassVar, Protocol, Self

NTP_EPOCH_OFFSET = 2_208_988_800
_CONTROL_ERRORS = (OSError, RuntimeError, ValueError, http.client.HTTPException)


class _NetControlHttp(Protocol):
    def post(
        self,
        path: str,
        payload: dict[str, Any] | None = None,
        *,
        timeout: float = 15.0,
    ) -> dict[str, Any]: ...


_HTTP_PROVIDER: Callable[[], _NetControlHttp] | None = None


def register_net_http_provider(provider: Callable[[], _NetControlHttp]) -> None:
    global _HTTP_PROVIDER
    _HTTP_PROVIDER = provider


def _format_host_port(host: str, port: int) -> str:
    if ":" in host and not host.startswith("["):
        return f"[{host}]:{port}"
    return f"{host}:{port}"


def _get_http() -> _NetControlHttp:
    if _HTTP_PROVIDER is None:
        from harness.mock_dc_client import _get_shared_net_http

        return _get_shared_net_http()
    return _HTTP_PROVIDER()


@dataclass(eq=False, repr=False)
class _NetServer:
    """Own a loopback server from its start reply through the final state snapshot."""

    host: str = "127.0.0.1"
    port: int = 0
    _endpoint: ClassVar[str]
    _timeout: ClassVar[float] = 15.0

    def __post_init__(self) -> None:
        self.requested_port = self.port
        self.port = 0
        self._http: _NetControlHttp | None = None
        self._id: int | None = None
        self._state: dict[str, Any] = {}
        self.cert_path: Path | None = None
        self._ca_cert_pem: str | None = None
        self._tmp_dir: tempfile.TemporaryDirectory[str] | None = None

    def _options(self) -> dict[str, Any]:
        raise NotImplementedError

    def start(self) -> Self:
        if self._id is not None:
            return self
        http = _get_http()
        payload = {
            "action": "start",
            "host": self.host,
            "port": self.requested_port,
            **self._options(),
        }
        resp = http.post(self._endpoint, payload, timeout=self._timeout)
        self._id = int(resp["id"])
        self._http = http
        self._state = {}
        self._ca_cert_pem = None
        try:
            self.port = int(resp["port"])
            self._configure(resp)
        except BaseException:
            self.stop()
            raise
        return self

    def _configure(self, resp: dict[str, Any]) -> None:
        ca_pem = resp.get("ca_cert_pem")
        if isinstance(ca_pem, str) and ca_pem:
            self._tmp_dir = tempfile.TemporaryDirectory(prefix="tdl_mock_tls_")
            cert_file = Path(self._tmp_dir.name) / "ca.pem"
            cert_file.write_text(ca_pem, encoding="utf-8")
            self._ca_cert_pem = ca_pem
            self.cert_path = cert_file

    @property
    def ca_cert_pem(self) -> str:
        if not self._ca_cert_pem:
            raise RuntimeError(
                f"{type(self).__name__} has no TLS certificate (use_tls=False or not started)"
            )
        return self._ca_cert_pem

    def _snapshot(self) -> dict[str, Any]:
        if self._http is not None and self._id is not None:
            self._state = self._http.post(
                self._endpoint, {"action": "state", "id": self._id}
            )
        return self._state

    def stop(self) -> None:
        try:
            if self._http is not None and self._id is not None:
                with contextlib.suppress(*_CONTROL_ERRORS):
                    self._snapshot()
                with contextlib.suppress(*_CONTROL_ERRORS):
                    self._http.post(self._endpoint, {"action": "stop", "id": self._id})
        finally:
            self._id = None
            self._http = None
            if self._tmp_dir is not None:
                tmp, self._tmp_dir = self._tmp_dir, None
                self.cert_path = None
                tmp.cleanup()

    def __enter__(self) -> Self:
        return self.start()

    def __exit__(self, *exc: object) -> None:
        self.stop()


@dataclass(eq=False, repr=False)
class _Proxy(_NetServer):
    _endpoint = "/v1/net/proxy"
    auth_credentials: tuple[str, str] | None = None

    @property
    def _scheme(self) -> str:
        raise NotImplementedError

    @property
    def url(self) -> str:
        authority = _format_host_port(self.host, self.port)
        if self.auth_credentials is not None:
            username, password = self.auth_credentials
            authority = f"{username}:{password}@{authority}"
        return f"{self._scheme}://{authority}"

    def _options(self) -> dict[str, Any]:
        opts = {"kind": self._scheme}
        if self.auth_credentials is not None:
            opts["username"], opts["password"] = self.auth_credentials
        return opts

    @property
    def accepted_targets(self) -> list[tuple[str, int]]:
        return [
            (str(host), int(port))
            for host, port in self._snapshot().get("accepted_targets", [])
        ]


class MockSocks5Server(_Proxy):
    """Loopback SOCKS5 proxy backed by `tdl-mock-dc`."""

    @property
    def _scheme(self) -> str:
        return "socks5"

    @property
    def auth_attempts(self) -> list[tuple[str, str, bool]]:
        return [
            (str(user), str(password), bool(ok))
            for user, password, ok in self._snapshot().get("auth_attempts", [])
        ]


@dataclass(eq=False, repr=False)
class MockHttpProxyServer(_Proxy):
    """Loopback HTTP/HTTPS CONNECT proxy backed by `tdl-mock-dc`."""

    use_tls: bool = False

    @property
    def _scheme(self) -> str:
        return "https" if self.use_tls else "http"

    def proxy_ca_env(self) -> dict[str, str]:
        if self.use_tls and self.cert_path is not None:
            return {"TDLN_PROXY_CA": str(self.cert_path)}
        return {}


@dataclass(eq=False, repr=False)
class MockNtpServer(_NetServer):
    """Loopback UDP SNTP v4 server backed by `tdl-mock-dc`."""

    _endpoint = "/v1/net/ntp"
    clock_skew_seconds: float = 0.0

    def _options(self) -> dict[str, Any]:
        return {"skew_ms": round(self.clock_skew_seconds * 1000.0)}

    @property
    def addr(self) -> str:
        return _format_host_port(self.host, self.port)

    @property
    def requests_received(self) -> list[bytes]:
        return [b"\x00" * 48] * int(self._snapshot().get("requests_received", 0))


@dataclass(eq=False, repr=False)
class MockUpdateServer(_NetServer):
    """Loopback GitHub Releases + Ed25519 asset server backed by `tdl-mock-dc`."""

    _endpoint = "/v1/net/update"
    _timeout = 30.0
    tag_name: str = "v9.9.9"
    payload_bytes: bytes = b"#!/bin/sh\necho mock-tdln-v9.9.9\n"
    tamper_checksum: bool = False
    tamper_archive: bool = False
    include_signature: bool = False
    use_asc_only: bool = False
    tamper_signature: bool = False
    return_404: bool = False
    prerelease_only: bool = False
    traversal_entry_name: str | None = None
    symlink_entry: bool = False
    use_tls: bool = False

    def __post_init__(self) -> None:
        super().__post_init__()
        self.base_url = ""
        self.signature_public_key_b64 = ""
        self.signature_public_key_bytes = b""

    @property
    def requests(self) -> list[tuple[str, str]]:
        return [
            ("GET", str(path)) for path in self._snapshot().get("requested_paths", [])
        ]

    def _options(self) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "tls": self.use_tls,
            "tag_name": self.tag_name,
            "payload_b64": base64.b64encode(self.payload_bytes).decode("ascii"),
            "tamper_checksum": self.tamper_checksum,
            "tamper_archive": self.tamper_archive,
            "include_signature": self.include_signature,
            "use_asc_only": self.use_asc_only,
            "tamper_signature": self.tamper_signature,
            "return_404": self.return_404,
            "prerelease_only": self.prerelease_only,
            "symlink_entry": self.symlink_entry,
        }
        if self.traversal_entry_name is not None:
            payload["traversal_entry_name"] = self.traversal_entry_name

        return payload

    def _configure(self, resp: dict[str, Any]) -> None:
        super()._configure(resp)
        self.base_url = str(resp["base_url"])
        self.signature_public_key_b64 = str(resp["public_key_b64"])
        self.signature_public_key_bytes = base64.b64decode(
            self.signature_public_key_b64
        )


__all__ = [
    "NTP_EPOCH_OFFSET",
    "MockHttpProxyServer",
    "MockNtpServer",
    "MockSocks5Server",
    "MockUpdateServer",
    "register_net_http_provider",
]
