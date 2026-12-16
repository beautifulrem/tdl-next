from __future__ import annotations

import hashlib
import json
import os
import re
import select
import shutil
import signal
import socket
import subprocess
import time
import urllib.error
import urllib.request
from collections.abc import Generator, Iterable, Mapping, Sequence
from contextlib import contextmanager
from pathlib import Path
from typing import Self

from harness.cli import CliResult, TdlRunner
from harness.fixtures import make_deterministic_bytes
from harness.mock_dc_client import MockChannel, MockFile, MultiDcMockCluster
from harness.pty_driver import PtySession
from helpers_media import non_part_files

__all__ = [
    "ServeHandle",
    "assert_cdn_route",
    "assert_file_hashes",
    "authenticated_cluster",
    "bootstrap_authenticated_cluster",
    "copy_tdl_to_sandbox",
    "download_seeded_file",
    "free_tcp_port",
    "http_request",
    "login",
    "seed_file",
    "sha256_bytes",
    "sha256_file",
    "uploaded_hashes",
]

_URL_RE = re.compile(r"https?://(?:\[[0-9A-Fa-f:]+\]|[^\s/\"':]+):\d+")
_BEARER_PATTERNS = (
    re.compile(r"Authorization:\s*Bearer\s+([A-Za-z0-9._~+/=-]{8,})", re.IGNORECASE),
    re.compile(
        r"(?:bearer_token|auth_token|token)\s*[:=]\s*[\"']?([A-Za-z0-9._~+/=-]{8,})",
        re.IGNORECASE,
    ),
    re.compile(r"Bearer\s*[:=]\s*[\"']?([A-Za-z0-9._~+/=-]{8,})", re.IGNORECASE),
    re.compile(
        r"\bBearer\s+(?=[A-Za-z0-9._~+/=-]*[0-9._~+/=-])([A-Za-z0-9._~+/=-]{8,})",
        re.IGNORECASE,
    ),
)


def free_tcp_port() -> int:
    """Return an available ephemeral TCP port on 127.0.0.1."""
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def sha256_bytes(data: bytes) -> str:
    """Return lowercase hex SHA-256 digest of ``data``."""
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    """Return lowercase hex SHA-256 digest of ``path`` streamed from disk."""
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def assert_file_hashes(files: Iterable[Path], expected: Iterable[str]) -> None:
    """Check every output, including duplicate contents, independently of order."""
    actual = sorted(map(sha256_file, files))
    wanted = sorted(expected)
    assert actual == wanted, f"Expected file hashes {wanted}, got {actual}"


def copy_tdl_to_sandbox(runner: TdlRunner, subdir: str) -> tuple[Path, TdlRunner]:
    """Copy the tdl binary into ``<workdir>/<subdir>`` so a self-update can replace it."""
    bin_dir = runner.sandbox.workdir / subdir
    bin_dir.mkdir(parents=True, exist_ok=True)
    target = bin_dir / runner.bin_path.name
    shutil.copy2(runner.bin_path, target)
    os.chmod(target, 0o755)
    return target, TdlRunner(target, runner.sandbox)


def login(
    runner: TdlRunner,
    cluster: MultiDcMockCluster,
    *,
    ns: str = "default",
    phone: str = "+8613858528382",
    password: str | None = None,
    pty: bool = False,
    extra_args: Sequence[str] = (),
    env: Mapping[str, str] | None = None,
    timeout: float | None = None,
) -> CliResult:
    """Run ``tdl login -T code`` against ``cluster`` and answer its prompts.

    The phone, the cluster's expected code and ``password`` (for 2FA) are piped
    to stdin, or typed at the prompts over a real terminal when ``pty`` is set;
    a PTY merges stdout and stderr into ``stdout``. ``timeout`` bounds the
    whole run when piped and each prompt under a PTY. The result is returned
    unchecked so login tests can assert on failures.
    """
    args = ["login", *extra_args]
    if not any(arg in ("--code", "-T", "--type") for arg in extra_args):
        args[1:1] = ["-T", "code"]
    if ns != "default":
        args = ["-n", ns, *args]
    run_env = {**cluster.dc_map_env(), **(env or {})}
    answers = [phone, cluster.state.expected_phone_code]
    if password is not None:
        answers.append(password)

    if not pty:
        return runner.run(
            args,
            input_text="".join(f"{answer}\n" for answer in answers),
            env=run_env,
            timeout=20.0 if timeout is None else timeout,
        )

    prompt_timeout = 15.0 if timeout is None else timeout
    argv = [str(runner.bin_path), *args]
    started = time.monotonic()
    with PtySession(
        argv,
        env=runner.sandbox.env(run_env),
        cwd=runner.sandbox.workdir,
        cols=100,
        rows=30,
    ) as sess:
        for prompt, answer in zip((r"phone", r"code", r"(password|2fa)"), answers):
            sess.read_until(re.compile(prompt, re.IGNORECASE), timeout=prompt_timeout)
            sess.drain(idle_ms=50.0, max_s=0.3)
            sess.send(f"{answer}\r")
        rc = sess.wait(timeout=prompt_timeout)
        output = sess.raw_output.decode("utf-8", errors="replace")
    return CliResult(
        args=argv,
        returncode=rc,
        stdout=output,
        stderr="",
        duration_s=time.monotonic() - started,
    )


def bootstrap_authenticated_cluster(
    runner: TdlRunner,
    cluster: MultiDcMockCluster,
    *,
    ns: str = "default",
    phone: str = "+8613858528382",
    password: str | None = None,
    pty: bool = False,
) -> dict[str, str]:
    """Log ``runner``'s sandbox in to ``cluster`` and return the env for later commands.

    The env is ``cluster.dc_map_env()`` plus ``TDLN_NS`` when ``ns`` is not the
    default namespace. Fails the test when the login does not succeed.
    """
    login(runner, cluster, ns=ns, phone=phone, password=password, pty=pty).assert_ok()
    env = cluster.dc_map_env()
    if ns != "default":
        env["TDLN_NS"] = ns
    return env


@contextmanager
def authenticated_cluster(
    runner: TdlRunner, *, pty: bool = False
) -> Generator[tuple[MultiDcMockCluster, dict[str, str]]]:
    """Start a fresh cluster and close it even if the initial login fails."""
    with MultiDcMockCluster() as cluster:
        yield cluster, bootstrap_authenticated_cluster(runner, cluster, pty=pty)


def seed_forward_target(cluster: MultiDcMockCluster, *, forum: bool = False) -> None:
    cluster.state.channels[2002] = MockChannel(
        id=2002,
        access_hash=333344445555,
        title="Forum Target" if forum else "Target Channel",
        username="targetchan",
        forum=forum,
    )


def seed_file(
    cluster: MultiDcMockCluster,
    *,
    file_id: int,
    dc_id: int = 2,
    size: int = 65536,
    seed: int = 0,
    file_name: str = "sample.bin",
    mime_type: str = "application/octet-stream",
    chat_id: int = 2001,
    msg_id: int = 11,
    cdn_enabled: bool = False,
    cdn_corrupt_hash: bool = False,
    cdn_iv: bytes | None = None,
    grouped_id: int | None = None,
    reply_to_msg_id: int | None = None,
    noforwards: bool = False,
    date: int = 1700000100,
    text: str = "",
    magic_prefix: bytes = b"",
) -> tuple[MockFile, str]:
    """Create a deterministic ``MockFile``, register it in ``cluster``, and return ``(file, sha256)``."""
    raw = make_deterministic_bytes(size, seed=seed)
    data = magic_prefix[: len(raw)] + raw[len(magic_prefix) :]

    mock_file = MockFile(
        file_id=file_id,
        dc_id=dc_id,
        data=data,
        file_name=file_name,
        mime_type=mime_type,
        cdn_enabled=cdn_enabled,
        cdn_corrupt_hash=cdn_corrupt_hash,
    )
    if cdn_iv is not None:
        mock_file.cdn_iv = cdn_iv
    cluster.state.register_file(
        mock_file,
        chat_id=chat_id,
        msg_id=msg_id,
        date=date,
        text=text,
        grouped_id=grouped_id,
        reply_to_msg_id=reply_to_msg_id,
        noforwards=noforwards,
    )

    return mock_file, sha256_bytes(data)


def download_seeded_file(
    runner: TdlRunner,
    env: Mapping[str, str],
    expected_sha: str,
    *flags: str,
    timeout: float = 30,
    msg_id: int = 11,
    out: Path | None = None,
) -> Path:
    """Download a seeded message and verify the only completed file."""
    if out is None:
        out = runner.sandbox.workdir / "out"
    out.mkdir(parents=True, exist_ok=True)
    runner.run(
        ["dl", "-u", f"https://t.me/c/2001/{msg_id}", "-d", str(out), *flags],
        env=env,
        timeout=timeout,
        check=True,
    )
    (download,) = non_part_files(out, recursive=False)
    assert sha256_file(download) == expected_sha
    return download


def assert_cdn_route(
    cluster: MultiDcMockCluster,
    *,
    fallback: bool,
    takeout: bool = False,
    reuploads: int = 0,
) -> None:
    audit = cluster.state.audit_log
    calls = [(entry.rpc_name, entry.dc_id) for entry in audit]
    cdn = ("upload.getCdnFile", 203)
    master = ("upload.getFile", 2)
    assert cdn in calls
    assert (master in calls[calls.index(cdn) + 1 :]) == fallback
    if not fallback:
        assert calls.count(cdn) >= 3, (
            "expected two transient errors and a successful retry"
        )
    if reuploads:
        assert (
            sum(entry.rpc_name == "upload.reuploadCdnFile" for entry in audit)
            >= reuploads
        )
    ids = {entry.takeout_id for entry in audit if entry.rpc_name == "upload.getFile"}
    assert len(ids) == 1 and (None not in ids) == takeout


def uploaded_hashes(cluster: MultiDcMockCluster) -> list[str]:
    """Hash one upload snapshot in part order, preserving duplicate files."""
    digests = []
    for file_id, parts in cluster.state.uploaded_parts.items():
        if not parts or sorted(parts) != list(range(len(parts))):
            raise AssertionError(
                f"Missing upload parts for file_id={file_id}: {sorted(parts)}"
            )
        digest = hashlib.sha256()
        for index in range(len(parts)):
            digest.update(parts[index])
        digests.append(digest.hexdigest())
    return sorted(digests)


_NO_PROXY_OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def http_request(
    url: str,
    *,
    headers: Mapping[str, str] | None = None,
    timeout: float = 5.0,
) -> tuple[int, dict[str, str], bytes]:
    """Perform an HTTP GET request returning ``(status, lowercased_headers, body)`` without raising on 4xx/5xx."""
    req = urllib.request.Request(url, headers=dict(headers or {}), method="GET")
    try:
        with _NO_PROXY_OPENER.open(req, timeout=timeout) as resp:
            resp_headers = {k.lower(): v for k, v in resp.headers.items()}
            return int(resp.status), resp_headers, resp.read()
    except urllib.error.HTTPError as exc:
        try:
            err_headers = {k.lower(): v for k, v in exc.headers.items()}
            body = exc.read()
            return int(exc.code), err_headers, body
        finally:
            exc.close()


def _parse_serve_output(output: str) -> tuple[str | None, str | None]:
    base_url: str | None = None
    token: str | None = None

    for line in output.splitlines():
        stripped = line.strip()
        if not stripped:
            continue
        if stripped.startswith("{") and stripped.endswith("}"):
            try:
                obj = json.loads(stripped)
            except json.JSONDecodeError:
                obj = None
            if isinstance(obj, dict):
                for key in ("url", "base_url", "addr", "listen"):
                    val = obj.get(key)
                    if isinstance(val, str) and val.startswith("http"):
                        base_url = val.rstrip("/")
                for key in ("token", "bearer_token", "auth_token"):
                    val = obj.get(key)
                    if isinstance(val, str) and val:
                        token = val

    if base_url is None:
        m_url = _URL_RE.search(output)
        if m_url:
            base_url = m_url.group(0).rstrip("/")

    if token is None:
        for pat in _BEARER_PATTERNS:
            m_tok = pat.search(output)
            if m_tok:
                token = m_tok.group(1)
                break

    return base_url, token


class ServeHandle:
    """Context manager launching ``tdl dl ... --serve --port <port>`` and tearing it down cleanly."""

    def __init__(
        self,
        runner: TdlRunner,
        dl_args: Sequence[str],
        *,
        env: Mapping[str, str] | None = None,
        port: int | None = None,
        cwd: Path | None = None,
        startup_timeout: float = 10.0,
    ) -> None:
        self.runner = runner
        self.dl_args = list(dl_args)
        self.env = dict(env) if env is not None else None
        self.port = port if port is not None else free_tcp_port()
        self.cwd = cwd
        self.startup_timeout = startup_timeout
        self.base_url = f"http://127.0.0.1:{self.port}"
        self.token: str | None = None
        self.stdout_text = ""
        self.stderr_text = ""
        self.proc: subprocess.Popen[bytes] | None = None
        self.result: CliResult | None = None

    def auth_headers(self, extra: Mapping[str, str] | None = None) -> dict[str, str]:
        headers: dict[str, str] = {}
        if self.token:
            headers["Authorization"] = f"Bearer {self.token}"
        if extra:
            headers.update(extra)
        return headers

    def __enter__(self) -> Self:
        if self.proc is not None:
            raise RuntimeError("ServeHandle is already running")
        args = ["dl", *self.dl_args, "--serve", "--port", str(self.port)]
        self.base_url = f"http://127.0.0.1:{self.port}"
        self.token = None
        self.result = None
        self.proc = self.runner.spawn(args, env=self.env, cwd=self.cwd)
        try:
            self._wait_for_startup(self.proc)
        except BaseException:
            self.close(allow_timeout=True)
            raise
        return self

    def _wait_for_startup(self, proc: subprocess.Popen[bytes]) -> None:
        stdout, stderr = bytearray(), bytearray()
        buffers: dict[int, bytearray] = {}
        for stream, target in ((proc.stdout, stdout), (proc.stderr, stderr)):
            if stream is not None:
                fd = stream.fileno()
                os.set_blocking(fd, False)
                buffers[fd] = target

        deadline = time.monotonic() + self.startup_timeout
        port_open = False
        while time.monotonic() < deadline:
            if not buffers:
                time.sleep(0.05)
            else:
                readable, _, _ = select.select(list(buffers), [], [], 0.05)
                for fd in readable:
                    try:
                        chunk = os.read(fd, 8192)
                    except BlockingIOError:
                        continue
                    except OSError:
                        chunk = b""
                    if chunk:
                        buffers[fd].extend(chunk)
                    else:
                        del buffers[fd]

            self.stdout_text = stdout.decode("utf-8", errors="replace")
            self.stderr_text = stderr.decode("utf-8", errors="replace")
            if proc.poll() is not None:
                raise RuntimeError(
                    f"tdl dl --serve exited prematurely ({proc.returncode}):\n"
                    f"stdout:\n{self.stdout_text}\nstderr:\n{self.stderr_text}"
                )
            url, token = _parse_serve_output(f"{self.stdout_text}\n{self.stderr_text}")
            self.base_url = url or self.base_url
            self.token = token or self.token
            if not port_open:
                try:
                    with socket.create_connection(
                        ("127.0.0.1", self.port), timeout=0.15
                    ):
                        port_open = True
                except OSError:
                    continue
            if self.token is not None:
                return

        raise TimeoutError(
            f"ServeHandle timed out waiting for 127.0.0.1:{self.port} after {self.startup_timeout}s "
            f"(port_open={port_open}, token_parsed={self.token is not None})\n"
            f"stdout:\n{self.stdout_text}\nstderr:\n{self.stderr_text}"
        )

    def close(self, *, allow_timeout: bool = False) -> CliResult | None:
        if self.proc is not None:
            proc = self.proc
            for stream in (proc.stdout, proc.stderr):
                if stream is not None:
                    try:
                        os.set_blocking(stream.fileno(), True)
                    except OSError:
                        pass
            try:
                self.result = self.runner.collect(
                    proc,
                    sig=signal.SIGTERM,
                    timeout=5.0,
                    allow_timeout=allow_timeout,
                )
            finally:
                self.proc = None
        return self.result

    def __exit__(self, *exc: object) -> None:
        self.close(allow_timeout=exc[0] is not None)
