from __future__ import annotations

import atexit
import contextlib
import json
import os
import select
import signal
import subprocess
import tempfile
import threading
import time
from dataclasses import dataclass
from pathlib import Path
from typing import IO, Any, Self

from harness._mock_dc_models import (
    FaultInjector,
    FaultRule,
    MockChannel,
    MockFile,
    MockForumTopic,
    MockMessage,
    MockUser,
    _ControlHttpClient,
    _decode_bytes,
    _parse_dc_ports,
)
from harness._mock_dc_state import _MockClusterState
from harness.net_client import (
    NTP_EPOCH_OFFSET,
    MockHttpProxyServer,
    MockNtpServer,
    MockSocks5Server,
    MockUpdateServer,
    register_net_http_provider,
)

_REPO_ROOT = Path(__file__).resolve().parents[3]


def resolve_mock_dc_bin(binary_path: Path | str | None = None) -> Path:
    """Resolve the `tdl-mock-dc` executable path from explicit arg, env, or target dir."""
    if binary_path is not None:
        p = Path(binary_path).expanduser().resolve()
        if not (p.is_file() and os.access(p, os.X_OK)):
            raise FileNotFoundError(
                f"tdl-mock-dc binary {p} does not exist or is not executable"
            )
        return p

    explicit = os.environ.get("TDLN_MOCK_DC_BIN")
    if explicit:
        p = Path(explicit).expanduser().resolve()
        if not (p.is_file() and os.access(p, os.X_OK)):
            raise FileNotFoundError(
                f"TDLN_MOCK_DC_BIN={explicit!r} does not exist or is not executable"
            )
        return p

    exe_name = "tdl-mock-dc.exe" if os.name == "nt" else "tdl-mock-dc"
    candidates = [
        _REPO_ROOT / "target" / "debug" / exe_name,
        _REPO_ROOT / "target" / "release" / exe_name,
    ]
    for cand in candidates:
        if cand.is_file() and os.access(cand, os.X_OK):
            return cand

    raise FileNotFoundError(
        "TDLN_MOCK_DC_BIN is not set and no binary was found at "
        f"{candidates[0]} or {candidates[1]}. "
        "Build it with `cargo build --bin tdl-mock-dc` or set TDLN_MOCK_DC_BIN."
    )


@dataclass
class _PooledMockDaemon:
    bin_path: Path
    host: str
    proc: subprocess.Popen[bytes]
    control_url: str
    dc1_endpoint: str
    public_key_pem: str
    cdn_public_key_pem: str
    dc_ports: dict[tuple[int, bool], int]
    http: _ControlHttpClient


def _terminate_proc(proc: subprocess.Popen[bytes]) -> None:
    if proc.poll() is None:
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        except PermissionError:
            proc.terminate()
        try:
            proc.wait(timeout=3.0)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            except PermissionError:
                proc.kill()
            with contextlib.suppress(subprocess.TimeoutExpired):
                proc.wait(timeout=3.0)
    for stream in (proc.stdin, proc.stdout, proc.stderr):
        if stream is not None:
            with contextlib.suppress(OSError):
                stream.close()


_POOL_LOCK = threading.Lock()
_IDLE_DAEMONS: list[_PooledMockDaemon] = []


class MultiDcMockCluster:
    """Subprocess & HTTP control-plane wrapper around the `tdl-mock-dc` Rust server."""

    def __init__(
        self,
        host: str = "127.0.0.1",
        binary_path: Path | str | None = None,
        *,
        reuse: bool | None = None,
    ) -> None:
        self._host = host
        self._binary_path = binary_path
        self._reuse = (
            (binary_path is None and host == "127.0.0.1")
            if reuse is None
            else bool(reuse)
        )
        self._leased_daemon: _PooledMockDaemon | None = None
        self._proc: subprocess.Popen[bytes] | None = None
        self._http: _ControlHttpClient | None = None
        self._state: _MockClusterState | None = None
        self._dc1_endpoint = ""
        self._public_key_pem = ""
        self._cdn_public_key_pem = ""
        self._control_url = ""

    @property
    def host(self) -> str:
        return self._host

    @property
    def control_url(self) -> str:
        if not self._control_url:
            raise RuntimeError("MultiDcMockCluster has not been started")
        return self._control_url

    @property
    def dc1_endpoint(self) -> str:
        if not self._dc1_endpoint:
            raise RuntimeError("MultiDcMockCluster has not been started")
        return self._dc1_endpoint

    @property
    def public_key_pem(self) -> str:
        if not self._public_key_pem:
            raise RuntimeError("MultiDcMockCluster has not been started")
        return self._public_key_pem

    @property
    def cdn_public_key_pem(self) -> str:
        if not self._cdn_public_key_pem:
            raise RuntimeError("MultiDcMockCluster has not been started")
        return self._cdn_public_key_pem

    @property
    def state(self) -> _MockClusterState:
        if self._state is None:
            raise RuntimeError("MultiDcMockCluster has not been started")
        return self._state

    @property
    def faults(self) -> FaultInjector:
        return self.state.faults

    def dc_map_env(self) -> dict[str, str]:
        return {
            "TDLN_MTPROTO_ENDPOINT": self.dc1_endpoint,
            "TDLN_TEST_DC_PUBKEY": self.public_key_pem,
            "TDLN_TEST_CDN_PUBKEY": self.cdn_public_key_pem,
        }

    def _attach_daemon(self, daemon: _PooledMockDaemon, *, leased: bool) -> None:
        self._leased_daemon = daemon if leased else None
        self._proc = daemon.proc
        self._control_url = daemon.control_url
        self._dc1_endpoint = daemon.dc1_endpoint
        self._public_key_pem = daemon.public_key_pem
        self._cdn_public_key_pem = daemon.cdn_public_key_pem
        self._http = daemon.http
        self._state = _MockClusterState(daemon.http, daemon.dc_ports)
        self._state._populate_local_defaults()

    def start(self, *, startup_timeout: float = 10.0) -> Self:
        if self._proc is not None:
            return self

        bin_path = resolve_mock_dc_bin(self._binary_path)
        if self._reuse:
            while True:
                candidate: _PooledMockDaemon | None = None
                with _POOL_LOCK:
                    for idx, item in enumerate(_IDLE_DAEMONS):
                        if item.bin_path == bin_path and item.host == self._host:
                            candidate = _IDLE_DAEMONS.pop(idx)
                            break
                if candidate is None:
                    break
                if candidate.proc.poll() is None:
                    try:
                        candidate.http.post("/v1/reset", {}, timeout=5.0)
                        self._attach_daemon(candidate, leased=True)
                        return self
                    except (OSError, RuntimeError):
                        pass
                _terminate_proc(candidate.proc)

        control_host = (
            f"[{self._host}]"
            if ":" in self._host and not self._host.startswith("[")
            else self._host
        )
        with tempfile.TemporaryFile() as stderr_file:
            proc = subprocess.Popen(
                [
                    str(bin_path),
                    "--control-addr",
                    f"{control_host}:0",
                    "--exit-on-stdin-eof",
                ],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=stderr_file,
                start_new_session=True,
            )
            self._proc = proc

            try:
                handshake = self._read_startup_handshake(
                    proc, stderr_file=stderr_file, timeout=startup_timeout
                )
                control_url = str(handshake["control_url"]).rstrip("/")
                dc1_endpoint = str(handshake["dc1_endpoint"])
                public_key_pem = str(handshake["dc_pubkey_pem"])
                cdn_public_key_pem = str(handshake["cdn_pubkey_pem"])
                dc_ports = _parse_dc_ports(handshake.get("dc_ports", {}))

                http = _ControlHttpClient(control_url)
                health = http.get("/v1/health", timeout=5.0)
                if not health.get("ok"):
                    raise RuntimeError(
                        f"tdl-mock-dc /v1/health returned unexpected payload: {health!r}"
                    )

                daemon = _PooledMockDaemon(
                    bin_path=bin_path,
                    host=self._host,
                    proc=proc,
                    control_url=control_url,
                    dc1_endpoint=dc1_endpoint,
                    public_key_pem=public_key_pem,
                    cdn_public_key_pem=cdn_public_key_pem,
                    dc_ports=dc_ports,
                    http=http,
                )
                self._attach_daemon(daemon, leased=self._reuse)
                return self
            except Exception:
                self.stop()
                raise

    @staticmethod
    def _read_startup_handshake(
        proc: subprocess.Popen[bytes],
        *,
        stderr_file: IO[bytes] | None = None,
        timeout: float,
    ) -> dict[str, Any]:
        if proc.stdout is None:
            raise RuntimeError("tdl-mock-dc stdout pipe unavailable")

        stdout_fd = proc.stdout.fileno()
        buf = bytearray()
        deadline = time.monotonic() + timeout

        while time.monotonic() < deadline:
            remaining = max(0.01, deadline - time.monotonic())
            readable, _, _ = select.select([stdout_fd], [], [], min(0.2, remaining))
            if readable:
                chunk = os.read(stdout_fd, 4096)
                if chunk:
                    buf.extend(chunk)
                    if b"\n" in buf:
                        line, _ = buf.split(b"\n", 1)
                        text = line.decode("utf-8", errors="replace").strip()
                        if text:
                            return json.loads(text)
                elif proc.poll() is not None:
                    break
            elif proc.poll() is not None:
                try:
                    rest = os.read(stdout_fd, 65536)
                    if rest:
                        buf.extend(rest)
                except OSError:
                    pass
                if b"\n" in buf:
                    line, _ = buf.split(b"\n", 1)
                    text = line.decode("utf-8", errors="replace").strip()
                    if text:
                        return json.loads(text)
                break

        stderr_text = ""
        if stderr_file is not None:
            try:
                stderr_file.seek(0)
                stderr_bytes = stderr_file.read(65536)
                stderr_text = stderr_bytes.decode("utf-8", errors="replace")
            except OSError:
                pass
        elif proc.stderr is not None:
            try:
                os.set_blocking(proc.stderr.fileno(), False)
                stderr_bytes = proc.stderr.read() or b""
                stderr_text = stderr_bytes.decode("utf-8", errors="replace")
            except OSError:
                pass
        stdout_text = buf.decode("utf-8", errors="replace")
        if proc.poll() is not None:
            raise RuntimeError(
                f"tdl-mock-dc exited prematurely ({proc.returncode}) before emitting handshake.\n"
                f"stdout: {stdout_text!r}\nstderr: {stderr_text!r}"
            )
        raise TimeoutError(
            f"Timed out waiting {timeout}s for tdl-mock-dc startup JSON.\n"
            f"stdout: {stdout_text!r}\nstderr: {stderr_text!r}"
        )

    def stop(self) -> None:
        if self._state is not None:
            self._state._detach_models()
        leased = self._leased_daemon
        self._leased_daemon = None
        proc = self._proc
        self._proc = None
        self._http = None
        self._state = None
        if leased is not None and proc is not None and proc.poll() is None:
            with _POOL_LOCK:
                _IDLE_DAEMONS.append(leased)
            return
        if proc is not None:
            _terminate_proc(proc)

    def reset(self) -> None:
        if self._http is None or self._state is None:
            raise RuntimeError("MultiDcMockCluster has not been started")
        self._http.post("/v1/reset", {})
        self._state._reset_local_and_seed_defaults()

    def clear_audit(self) -> None:
        if self._http is None:
            raise RuntimeError("MultiDcMockCluster has not been started")
        self._http.post("/v1/audit/clear", {})

    def clear_sent(self) -> None:
        if self._http is None:
            raise RuntimeError("MultiDcMockCluster has not been started")
        self._http.post("/v1/sent/clear", {})

    def clear_uploaded(self) -> None:
        if self._http is None:
            raise RuntimeError("MultiDcMockCluster has not been started")
        self._http.post("/v1/uploaded/clear", {})

    def seed_auth_key(
        self,
        auth_key: bytes,
        *,
        auth_key_id: int | None = None,
        dc_id: int | None = None,
        authorized: bool = True,
    ) -> int:
        kid = self.state._seed_auth_key_remote(
            auth_key,
            auth_key_id=auth_key_id,
            dc_id=dc_id,
            authorized=authorized,
        )
        self.state._local_auth_keys[kid] = bytes(auth_key)
        return kid

    def __enter__(self) -> Self:
        return self.start()

    def __exit__(self, *exc: object) -> None:
        self.stop()


_SHARED_NET_LOCK = threading.Lock()
_SHARED_NET_CLUSTER: MultiDcMockCluster | None = None


def shutdown_mock_dc_pool() -> None:
    global _SHARED_NET_CLUSTER
    with _POOL_LOCK:
        daemons = list(_IDLE_DAEMONS)
        _IDLE_DAEMONS.clear()
    for d in daemons:
        _terminate_proc(d.proc)
    with _SHARED_NET_LOCK:
        cluster = _SHARED_NET_CLUSTER
        _SHARED_NET_CLUSTER = None
    if cluster is not None:
        cluster.stop()


atexit.register(shutdown_mock_dc_pool)


def _get_shared_net_http() -> _ControlHttpClient:
    global _SHARED_NET_CLUSTER
    with _SHARED_NET_LOCK:
        if (
            _SHARED_NET_CLUSTER is None
            or _SHARED_NET_CLUSTER._proc is None
            or _SHARED_NET_CLUSTER._proc.poll() is not None
            or _SHARED_NET_CLUSTER._http is None
        ):
            if _SHARED_NET_CLUSTER is not None:
                _SHARED_NET_CLUSTER.stop()
            cluster = MultiDcMockCluster(reuse=False)
            cluster.start()
            _SHARED_NET_CLUSTER = cluster
        assert _SHARED_NET_CLUSTER._http is not None
        return _SHARED_NET_CLUSTER._http


register_net_http_provider(_get_shared_net_http)

# Re-exported helper used by harness_selftest unit tests.
_REEXPORTED_HELPERS = (_decode_bytes,)

__all__ = [
    "NTP_EPOCH_OFFSET",
    "FaultInjector",
    "FaultRule",
    "MockChannel",
    "MockFile",
    "MockForumTopic",
    "MockHttpProxyServer",
    "MockMessage",
    "MockNtpServer",
    "MockSocks5Server",
    "MockUpdateServer",
    "MockUser",
    "MultiDcMockCluster",
    "resolve_mock_dc_bin",
    "shutdown_mock_dc_pool",
]
