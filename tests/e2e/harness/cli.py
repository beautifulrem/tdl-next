from __future__ import annotations

import json
import os
import signal
import subprocess
import time
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, Any, Self

if TYPE_CHECKING:
    from conftest import Sandbox


@dataclass(frozen=True)
class CliResult:
    args: list[str]
    returncode: int
    stdout: str
    stderr: str
    duration_s: float

    def json(self) -> Any:
        return json.loads(self.stdout)

    def jsonl(self) -> list[dict[str, Any]]:
        out: list[dict[str, Any]] = []
        for line in self.stdout.splitlines():
            stripped = line.strip()
            if stripped:
                out.append(json.loads(stripped))
        return out

    def assert_ok(self) -> CliResult:
        if self.returncode != 0:
            raise AssertionError(
                f"Expected exit code 0, got {self.returncode} for {self.args!r}\n"
                f"stdout:\n{self.stdout}\nstderr:\n{self.stderr}"
            )
        return self

    def assert_exit(self, code: int) -> CliResult:
        if self.returncode != code:
            raise AssertionError(
                f"Expected exit code {code}, got {self.returncode} for {self.args!r}\n"
                f"stdout:\n{self.stdout}\nstderr:\n{self.stderr}"
            )
        return self


class TdlRunner:
    def __init__(
        self,
        bin_path: Path,
        sandbox: Sandbox,
        base_env: Mapping[str, str] | None = None,
    ) -> None:
        self.bin_path = Path(bin_path)
        self.sandbox = sandbox
        self.base_env = dict(base_env) if base_env else {}
        self._spawned: list[subprocess.Popen[bytes]] = []

    def _build_env(
        self,
        env: Mapping[str, str] | None,
        *,
        replace_env: bool = False,
    ) -> dict[str, str]:
        if replace_env and env is not None:
            return dict(env)
        merged = self.sandbox.env(self.base_env)
        if env:
            merged.update(env)
        return merged

    @staticmethod
    def _signal_group(proc: subprocess.Popen[bytes], sig: int) -> None:
        if os.name != "posix":
            if sig == signal.SIGKILL:
                proc.kill()
            else:
                proc.terminate()
            return
        try:
            os.killpg(proc.pid, sig)
        except ProcessLookupError:
            pass
        except PermissionError:
            proc.send_signal(sig)

    def run(
        self,
        args: Sequence[str],
        *,
        input_text: str | None = None,
        env: Mapping[str, str] | None = None,
        replace_env: bool = False,
        cwd: Path | None = None,
        timeout: float = 30.0,
        check: bool = False,
    ) -> CliResult:
        argv = [str(self.bin_path), *args]
        run_cwd = str(cwd if cwd is not None else self.sandbox.workdir)
        run_env = self._build_env(env, replace_env=replace_env)
        t0 = time.monotonic()
        proc = subprocess.Popen(
            argv,
            stdin=subprocess.PIPE if input_text is not None else subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            cwd=run_cwd,
            env=run_env,
            start_new_session=True,
        )
        self._spawned.append(proc)
        try:
            try:
                stdout_b, stderr_b = proc.communicate(
                    input=input_text.encode("utf-8")
                    if input_text is not None
                    else None,
                    timeout=timeout,
                )
            except subprocess.TimeoutExpired as exc:
                self._signal_group(proc, signal.SIGKILL)
                stdout_b, stderr_b = proc.communicate(timeout=5.0)
                raise subprocess.TimeoutExpired(
                    argv, timeout, output=stdout_b, stderr=stderr_b
                ) from exc
        finally:
            if proc in self._spawned:
                self._spawned.remove(proc)
        duration = time.monotonic() - t0
        res = CliResult(
            args=argv,
            returncode=proc.returncode,
            stdout=stdout_b.decode("utf-8", errors="replace"),
            stderr=stderr_b.decode("utf-8", errors="replace"),
            duration_s=duration,
        )
        if check:
            res.assert_ok()
        return res

    def spawn(
        self,
        args: Sequence[str],
        *,
        env: Mapping[str, str] | None = None,
        replace_env: bool = False,
        cwd: Path | None = None,
        stdin_pipe: bool = False,
    ) -> subprocess.Popen[bytes]:
        argv = [str(self.bin_path), *args]
        run_cwd = str(cwd if cwd is not None else self.sandbox.workdir)
        run_env = self._build_env(env, replace_env=replace_env)
        proc = subprocess.Popen(
            argv,
            stdin=subprocess.PIPE if stdin_pipe else subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            cwd=run_cwd,
            env=run_env,
            start_new_session=True,
        )
        self._spawned.append(proc)
        return proc

    def kill_and_collect(
        self,
        proc: subprocess.Popen[bytes],
        sig: int = signal.SIGKILL,
        timeout: float = 10.0,
        *,
        allow_timeout: bool = False,
    ) -> CliResult:
        t0 = time.monotonic()
        if proc.poll() is None:
            self._signal_group(proc, sig)

        timed_out = False
        try:
            stdout_b, stderr_b = proc.communicate(timeout=timeout)
        except subprocess.TimeoutExpired:
            timed_out = True
            self._signal_group(proc, signal.SIGKILL)
            stdout_b, stderr_b = proc.communicate(timeout=5.0)

        duration = time.monotonic() - t0
        if proc in self._spawned:
            self._spawned.remove(proc)
        if timed_out and sig != signal.SIGKILL and not allow_timeout:
            raise TimeoutError(
                f"Process {proc.pid} did not exit within {timeout}s after signal {sig} "
                f"(force-killed with SIGKILL)\n"
                f"stdout:\n{stdout_b.decode('utf-8', errors='replace')}\n"
                f"stderr:\n{stderr_b.decode('utf-8', errors='replace')}"
            )
        args = (
            list(proc.args)
            if isinstance(proc.args, (list, tuple))
            else [str(proc.args)]
        )
        return CliResult(
            args=[str(a) for a in args],
            returncode=proc.returncode if proc.returncode is not None else -1,
            stdout=stdout_b.decode("utf-8", errors="replace"),
            stderr=stderr_b.decode("utf-8", errors="replace"),
            duration_s=duration,
        )

    def cleanup(self) -> None:
        for proc in list(self._spawned):
            if proc.poll() is None:
                self._signal_group(proc, signal.SIGKILL)
            try:
                proc.wait(timeout=3.0)
            except subprocess.TimeoutExpired:
                pass
            for stream in (proc.stdin, proc.stdout, proc.stderr):
                if stream is not None:
                    try:
                        stream.close()
                    except OSError:
                        pass
        self._spawned.clear()

    def __enter__(self) -> Self:
        return self

    def __exit__(self, *exc: object) -> None:
        self.cleanup()
