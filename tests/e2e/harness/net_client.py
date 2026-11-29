from __future__ import annotations

import base64
import contextlib
import tempfile
from collections.abc import Callable
from pathlib import Path
from typing import Any, Protocol, Self

NTP_EPOCH_OFFSET = 2_208_988_800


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


def _get_http() -> _NetControlHttp:
    if _HTTP_PROVIDER is None:
        from harness.mock_dc_client import _get_shared_net_http

        return _get_shared_net_http()
    return _HTTP_PROVIDER()


class MockSocks5Server:
    """Loopback SOCKS5 proxy backed by `tdl-mock-dc` `/v1/net/proxy`."""

    def __init__(
        self,
        host: str = "127.0.0.1",
        port: int = 0,
        auth_credentials: tuple[str, str] | None = None,
    ) -> None:
        self.host = host
        self.requested_port = port
        self.port: int = 0
        self.auth_credentials = auth_credentials
        self._http: _NetControlHttp | None = None
        self._id: int | None = None
        self._cached_targets: list[tuple[str, int]] = []
        self._cached_auth_attempts: list[tuple[str, str, bool]] = []

    @property
    def url(self) -> str:
        if self.auth_credentials is not None:
            u, p = self.auth_credentials
            return f"socks5://{u}:{p}@{self.host}:{self.port}"
        return f"socks5://{self.host}:{self.port}"

    def _refresh_state(self) -> None:
        if self._http is None or self._id is None:
            return
        resp = self._http.post("/v1/net/proxy", {"action": "state", "id": self._id})
        self._cached_targets = [
            (str(item[0]), int(item[1])) for item in resp.get("accepted_targets", [])
        ]
        self._cached_auth_attempts = [
            (str(item[0]), str(item[1]), bool(item[2]))
            for item in resp.get("auth_attempts", [])
        ]

    @property
    def accepted_targets(self) -> list[tuple[str, int]]:
        self._refresh_state()
        return list(self._cached_targets)

    @property
    def auth_attempts(self) -> list[tuple[str, str, bool]]:
        self._refresh_state()
        return list(self._cached_auth_attempts)

    def start(self) -> Self:
        if self._id is not None:
            return self
        http = _get_http()
        payload: dict[str, Any] = {
            "action": "start",
            "kind": "socks5",
            "host": self.host,
            "port": self.requested_port,
        }
        if self.auth_credentials is not None:
            payload["username"] = self.auth_credentials[0]
            payload["password"] = self.auth_credentials[1]
        resp = http.post("/v1/net/proxy", payload)
        self._http = http
        self._id = int(resp["id"])
        self.port = int(resp["port"])
        return self

    def stop(self) -> None:
        if self._http is not None and self._id is not None:
            with contextlib.suppress(OSError, RuntimeError):
                self._refresh_state()
            with contextlib.suppress(OSError, RuntimeError):
                self._http.post("/v1/net/proxy", {"action": "stop", "id": self._id})
        self._id = None
        self._http = None

    def __enter__(self) -> Self:
        return self.start()

    def __exit__(self, *exc: object) -> None:
        self.stop()


class MockHttpProxyServer:
    """Loopback HTTP/HTTPS `CONNECT` proxy backed by `tdl-mock-dc` `/v1/net/proxy`."""

    def __init__(
        self,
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
        self.cert_path: Path | None = None
        self._ca_cert_pem: str | None = None
        self._tmp_dir: tempfile.TemporaryDirectory[str] | None = None
        self._http: _NetControlHttp | None = None
        self._id: int | None = None
        self._cached_targets: list[tuple[str, int]] = []

    @property
    def url(self) -> str:
        scheme = "https" if self.use_tls else "http"
        if self.auth_credentials is not None:
            u, p = self.auth_credentials
            return f"{scheme}://{u}:{p}@{self.host}:{self.port}"
        return f"{scheme}://{self.host}:{self.port}"

    @property
    def ca_cert_pem(self) -> str:
        if not self.use_tls or not self._ca_cert_pem:
            raise RuntimeError(
                "MockHttpProxyServer has no TLS certificate (use_tls=False or not started)"
            )
        return self._ca_cert_pem

    def proxy_ca_env(self) -> dict[str, str]:
        if self.use_tls and self.cert_path is not None:
            return {"TDLN_PROXY_CA": str(self.cert_path)}
        return {}

    def _refresh_state(self) -> None:
        if self._http is None or self._id is None:
            return
        resp = self._http.post("/v1/net/proxy", {"action": "state", "id": self._id})
        self._cached_targets = [
            (str(item[0]), int(item[1])) for item in resp.get("accepted_targets", [])
        ]

    @property
    def accepted_targets(self) -> list[tuple[str, int]]:
        self._refresh_state()
        return list(self._cached_targets)

    def start(self) -> Self:
        if self._id is not None:
            return self
        http = _get_http()
        payload: dict[str, Any] = {
            "action": "start",
            "kind": "https" if self.use_tls else "http",
            "host": self.host,
            "port": self.requested_port,
        }
        if self.auth_credentials is not None:
            payload["username"] = self.auth_credentials[0]
            payload["password"] = self.auth_credentials[1]
        resp = http.post("/v1/net/proxy", payload)
        self._http = http
        self._id = int(resp["id"])
        self.port = int(resp["port"])
        ca_pem = resp.get("ca_cert_pem")
        if self.use_tls and isinstance(ca_pem, str):
            self._ca_cert_pem = ca_pem
            self._tmp_dir = tempfile.TemporaryDirectory(prefix="tdl_mock_https_proxy_")
            cert_file = Path(self._tmp_dir.name) / "ca.pem"
            cert_file.write_text(ca_pem, encoding="utf-8")
            self.cert_path = cert_file
        return self

    def stop(self) -> None:
        if self._http is not None and self._id is not None:
            with contextlib.suppress(OSError, RuntimeError):
                self._refresh_state()
            with contextlib.suppress(OSError, RuntimeError):
                self._http.post("/v1/net/proxy", {"action": "stop", "id": self._id})
        self._id = None
        self._http = None
        if self._tmp_dir is not None:
            self._tmp_dir.cleanup()
            self._tmp_dir = None
            self.cert_path = None

    def __enter__(self) -> Self:
        return self.start()

    def __exit__(self, *exc: object) -> None:
        self.stop()


class MockNtpServer:
    """Loopback UDP SNTP v4 server backed by `tdl-mock-dc` `/v1/net/ntp`."""

    def __init__(
        self,
        host: str = "127.0.0.1",
        port: int = 0,
        clock_skew_seconds: float = 0.0,
    ) -> None:
        self.host = host
        self.requested_port = port
        self.port: int = 0
        self.clock_skew_seconds = clock_skew_seconds
        self._http: _NetControlHttp | None = None
        self._id: int | None = None
        self._cached_count: int = 0

    @property
    def addr(self) -> str:
        return f"{self.host}:{self.port}"

    def _refresh_state(self) -> None:
        if self._http is None or self._id is None:
            return
        resp = self._http.post("/v1/net/ntp", {"action": "state", "id": self._id})
        self._cached_count = int(resp.get("requests_received", 0))

    @property
    def requests_received(self) -> list[bytes]:
        self._refresh_state()
        return [b"\x00" * 48] * self._cached_count

    def start(self) -> Self:
        if self._id is not None:
            return self
        http = _get_http()
        resp = http.post(
            "/v1/net/ntp",
            {
                "action": "start",
                "host": self.host,
                "port": self.requested_port,
                "skew_ms": round(self.clock_skew_seconds * 1000.0),
            },
        )
        self._http = http
        self._id = int(resp["id"])
        self.port = int(resp["port"])
        return self

    def stop(self) -> None:
        if self._http is not None and self._id is not None:
            with contextlib.suppress(OSError, RuntimeError):
                self._refresh_state()
            with contextlib.suppress(OSError, RuntimeError):
                self._http.post("/v1/net/ntp", {"action": "stop", "id": self._id})
        self._id = None
        self._http = None

    def __enter__(self) -> Self:
        return self.start()

    def __exit__(self, *exc: object) -> None:
        self.stop()


class MockUpdateServer:
    """Loopback GitHub Releases + Ed25519 asset server backed by `tdl-mock-dc` `/v1/net/update`."""

    def __init__(
        self,
        host: str = "127.0.0.1",
        port: int = 0,
        tag_name: str = "v9.9.9",
        payload_bytes: bytes = b"#!/bin/sh\necho mock-tdln-v9.9.9\n",
        tamper_checksum: bool = False,
        tamper_archive: bool = False,
        include_signature: bool = False,
        use_asc_only: bool = False,
        tamper_signature: bool = False,
        omit_signature_asset: bool = False,
        return_404: bool = False,
        prerelease_only: bool = False,
        traversal_entry_name: str | None = None,
        symlink_entry: bool = False,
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
        self.use_asc_only = use_asc_only
        self.tamper_signature = tamper_signature
        self.omit_signature_asset = omit_signature_asset
        self.return_404 = return_404
        self.prerelease_only = prerelease_only
        self.traversal_entry_name = traversal_entry_name
        self.symlink_entry = symlink_entry
        self.use_tls = use_tls

        self.base_url: str = ""
        self.cert_path: Path | None = None
        self._ca_cert_pem: str | None = None
        self._tmp_dir: tempfile.TemporaryDirectory[str] | None = None
        self.signature_public_key_b64: str = ""
        self.signature_public_key_pem: str = ""
        self.signature_public_key_bytes: bytes = b""

        self._http: _NetControlHttp | None = None
        self._id: int | None = None
        self._cached_paths: list[str] = []

    @property
    def ca_cert_pem(self) -> str:
        if not self.use_tls or not self._ca_cert_pem:
            raise RuntimeError(
                "MockUpdateServer has no TLS certificate (use_tls=False or not started)"
            )
        return self._ca_cert_pem

    def _refresh_state(self) -> None:
        if self._http is None or self._id is None:
            return
        resp = self._http.post("/v1/net/update", {"action": "state", "id": self._id})
        self._cached_paths = [str(p) for p in resp.get("requested_paths", [])]

    @property
    def requests(self) -> list[tuple[str, str]]:
        self._refresh_state()
        return [("GET", p) for p in self._cached_paths]

    def start(self) -> Self:
        if self._id is not None:
            return self
        http = _get_http()
        payload: dict[str, Any] = {
            "action": "start",
            "host": self.host,
            "port": self.requested_port,
            "tls": self.use_tls,
            "tag_name": self.tag_name,
            "payload_b64": base64.b64encode(self.payload_bytes).decode("ascii"),
            "tamper_checksum": self.tamper_checksum,
            "tamper_archive": self.tamper_archive,
            "include_signature": self.include_signature,
            "use_asc_only": self.use_asc_only,
            "tamper_signature": self.tamper_signature,
            "omit_signature_asset": self.omit_signature_asset,
            "return_404": self.return_404,
            "prerelease_only": self.prerelease_only,
            "symlink_entry": self.symlink_entry,
        }
        if self.traversal_entry_name is not None:
            payload["traversal_entry_name"] = self.traversal_entry_name

        resp = http.post("/v1/net/update", payload, timeout=30.0)
        self._http = http
        self._id = int(resp["id"])
        self.port = int(resp["port"])
        self.base_url = str(resp["base_url"])
        self.signature_public_key_b64 = str(resp["public_key_b64"])
        self.signature_public_key_pem = str(resp["public_key_pem"])
        self.signature_public_key_bytes = base64.b64decode(self.signature_public_key_b64)

        ca_pem = resp.get("ca_cert_pem")
        if self.use_tls and isinstance(ca_pem, str):
            self._ca_cert_pem = ca_pem
            self._tmp_dir = tempfile.TemporaryDirectory(prefix="tdl_mock_update_tls_")
            cert_file = Path(self._tmp_dir.name) / "ca.pem"
            cert_file.write_text(ca_pem, encoding="utf-8")
            self.cert_path = cert_file
        return self

    def stop(self) -> None:
        if self._http is not None and self._id is not None:
            with contextlib.suppress(OSError, RuntimeError):
                self._refresh_state()
            with contextlib.suppress(OSError, RuntimeError):
                self._http.post("/v1/net/update", {"action": "stop", "id": self._id})
        self._id = None
        self._http = None
        if self._tmp_dir is not None:
            self._tmp_dir.cleanup()
            self._tmp_dir = None
            self.cert_path = None

    def __enter__(self) -> Self:
        return self.start()

    def __exit__(self, *exc: object) -> None:
        self.stop()


__all__ = [
    "NTP_EPOCH_OFFSET",
    "MockHttpProxyServer",
    "MockNtpServer",
    "MockSocks5Server",
    "MockUpdateServer",
    "register_net_http_provider",
]
